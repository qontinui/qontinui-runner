"""
GUI Automation Module

Single Responsibility: Handle GUI interaction and action execution
- Execute actions via qontinui ActionExecutor
- Execute workflows and nested workflows
- Track execution hierarchy with ExecutionTree
- Collect execution data via UnifiedDataCollector
- Handle special action types (RUN_WORKFLOW, GO_TO_STATE, FIND, AI_PROMPT, RUN_PROMPT_SEQUENCE)
- Handle accessibility-based targeting via AccessibilityCaptureService
"""

import contextlib
import logging
import time
from collections.abc import Callable
from contextvars import ContextVar
from dataclasses import dataclass
from typing import Any

from ai_prompt_executor import AIPromptExecutor
from gemini_executor import GeminiExecutor
from run_outcome import Run, current_run, note_problem
from services.accessibility_capture_service import AccessibilityCaptureService
from step_failure import Step, current_step, error_text, in_step, plain

logger = logging.getLogger(__name__)

try:
    from qontinui import Location, navigation_api, registry
    from qontinui_schemas.config.models import Action

    QONTINUI_AVAILABLE = True
except ImportError:
    QONTINUI_AVAILABLE = False
    logger.debug("Qontinui library not available")

# The limit that later versions of the library set for the workflows they nest themselves.
MAX_NESTED_WORKFLOWS = 50


class WorkflowNestingError(Exception):
    """Workflows call each other too deeply, which mostly means without an end."""


@dataclass
class _Nesting:
    """The workflows running inside each other, from the one that nothing called."""

    depth: int = 0
    error: WorkflowNestingError | None = None  # Ends all of them


# Of the running code and not of the module: a run and a navigation can be on at once, and
# the last step of a stopped run can still hang when the next one starts.
_nesting: ContextVar[_Nesting | None] = ContextVar("nesting", default=None)


def _too_deep() -> bool:
    nesting = _nesting.get()
    return nesting is not None and nesting.error is not None


def current_run_is_over() -> bool:
    run = current_run()
    return run is not None and run.over


class GUIAutomation:
    """
    Manages GUI interaction and action execution.

    Responsibilities:
    - Execute individual actions via ActionExecutor
    - Execute workflows sequentially
    - Track execution hierarchy
    - Collect execution data
    - Handle special action types
    """

    def __init__(
        self,
        emit_log_fn: Callable[[str, str], None],
        emit_tree_event_fn: Callable[[str, Any, dict | None], None],
        execution_tree: Any,
        unified_data_collector: Any,
        action_executor: Any,
        state_executor: Any,
        workflows: dict,
        images: dict,
        get_image_name_fn: Callable[[str], str | None],
        get_action_definition_fn: Callable[[str], Any],
        emit_named_event_fn: Callable[[str, dict], None] | None = None,
        no_action_executor_reason: str | None = None,
    ):
        """
        Initialize GUI automation module.

        Args:
            emit_log_fn: Function to emit log messages
            emit_tree_event_fn: Function to emit tree events
            execution_tree: ExecutionTree instance for tracking hierarchy
            unified_data_collector: UnifiedDataCollector for data collection
            action_executor: ActionExecutor from qontinui library
            state_executor: StateExecutor from qontinui library
            workflows: Dictionary of workflow definitions
            images: Dictionary of loaded images
            get_image_name_fn: Function to get image name by ID
            get_action_definition_fn: Function to get action definition
            emit_named_event_fn: Function to emit the library executor's own events
            no_action_executor_reason: Why there is no action_executor, if there is none
        """
        self.emit_log = emit_log_fn
        self.emit_tree_event = emit_tree_event_fn
        self.execution_tree = execution_tree
        self.unified_data_collector = unified_data_collector
        self.action_executor = action_executor
        self.state_executor = state_executor
        self.workflows = workflows
        self.images = images
        self.get_image_name = get_image_name_fn
        self.get_action_definition = get_action_definition_fn
        self.no_action_executor_reason = no_action_executor_reason
        # Whether workflows outside a run (a navigation) may go on. A run has its own say.
        self.is_running = False
        self._is_paused = False
        self._pause_event = None  # Will be set by executor
        self.pause_between_steps_seconds = 0.5
        self._last_find_location = None

        # Initialize AI prompt executors for AI_PROMPT and RUN_PROMPT_SEQUENCE actions
        self.ai_prompt_executor = AIPromptExecutor(emit_log_fn=emit_log_fn)
        self.gemini_executor = GeminiExecutor(emit_log_fn=emit_log_fn)

        # Activity timeline capture callback (set by executor, optional)
        self._emit_timeline_capture: Callable[[dict], None] | None = None

        # Pre-action callback for trajectory logging (set by executor, optional)
        self._pre_action_callback: Callable[[str], None] | None = None

        # Initialize accessibility capture service for ref-based actions
        self._accessibility_service: AccessibilityCaptureService | None = None

        if emit_named_event_fn is not None:
            self._take_over_library_events(emit_named_event_fn)

    def _take_over_library_events(self, emit_named_event: Callable[[str, dict], None]) -> None:
        """Send the library executor's events through the bridge, and read them.

        The library catches a step's error and returns only ``False``; the event it prints
        to standard output is the one place where the error's text stands.
        """
        if self.action_executor is None:
            return

        def emit_event(event_name: str, data: dict) -> None:
            step = current_step()
            if step is not None and event_name == "action_execution":
                if data.get("success") is False:
                    step.note_error(data.get("error"))
            emit_named_event(event_name, data)

        self.action_executor._emit_event = emit_event
        # Its sub-executors hold the method that was bound when it was built.
        context = getattr(self.action_executor, "context", None)
        if context is not None:
            context.emit_event = emit_event

    def _step_error(self, message: str) -> None:
        """Log why the step in progress fails, and keep it as the step's reason."""
        self.emit_log("error", message)
        step = current_step()
        if step is not None:
            step.note_error(message)

    def set_timeline_capture_fn(self, fn: Callable[[dict], None]) -> None:
        """Set the callback for emitting activity timeline captures."""
        self._emit_timeline_capture = fn

    def _emit_capture_for_action(self, action_type: str, success: bool) -> None:
        """Emit a rich activity timeline capture after an action completes.

        Screenpipe-inspired: captures real screen content (accessibility tree text
        or OCR) and emits it to the Rust side for searchable timeline storage.

        Uses a paired-capture approach:
        1. Try accessibility tree text (fast, structured) if connected
        2. Fall back to action summary if a11y not available
        """
        if not self._emit_timeline_capture:
            return

        try:
            text_content = ""
            source_type = "accessibility"
            element_count = 0
            confidence = 1.0 if success else 0.0
            app_name = None
            window_title = None
            url = None

            # Try to capture rich text from the accessibility tree
            a11y_service = self._accessibility_service
            if a11y_service and a11y_service.is_connected():
                try:
                    import asyncio

                    # Capture a11y tree snapshot
                    loop = asyncio.get_event_loop()
                    if loop.is_running():
                        # We're already in an async context — use create_task
                        import concurrent.futures

                        with concurrent.futures.ThreadPoolExecutor() as pool:
                            snapshot = pool.submit(asyncio.run, a11y_service.capture_tree()).result(
                                timeout=3.0
                            )
                    else:
                        snapshot = asyncio.run(a11y_service.capture_tree())

                    # Extract text from tree nodes
                    text_parts = []
                    self._walk_a11y_tree(snapshot.root, text_parts, depth=0)
                    text_content = " ".join(text_parts)
                    element_count = snapshot.total_nodes
                    url = snapshot.url
                    window_title = snapshot.title
                    confidence = snapshot.interactive_nodes / max(snapshot.total_nodes, 1)
                except Exception as e:
                    self.emit_log("debug", f"A11y tree capture failed, using summary: {e}")

            # Fallback: action summary with context
            if not text_content:
                source_type = "ocr"  # Mark as lower-quality source
                confidence = 0.5
                # Include action context for searchability
                state_name = ""
                if self.state_executor and self.state_executor.current_state:
                    state_name = f" in state '{self.state_executor.current_state}'"
                text_content = f"Action: {action_type} (success={success}){state_name}"

            capture_data = {
                "textContent": text_content[:5000],  # Cap at 5KB
                "sourceType": source_type,
                "captureMode": "black_box",
                "appName": app_name,
                "windowTitle": window_title,
                "url": url,
                "elementCount": element_count,
                "confidence": confidence,
            }
            self._emit_timeline_capture(capture_data)
        except Exception as e:
            self.emit_log("debug", f"Timeline capture failed (non-fatal): {e}")

    @staticmethod
    def _walk_a11y_tree(node, parts: list, depth: int = 0) -> None:
        """Recursively extract text from accessibility tree nodes."""
        if depth > 200:
            return
        if node.name:
            parts.append(node.name)
        if node.value and node.value != node.name:
            parts.append(node.value)
        if node.description and node.description not in (node.name, node.value):
            parts.append(node.description)
        for child in node.children:
            GUIAutomation._walk_a11y_tree(child, parts, depth + 1)

    def _get_accessibility_service(self) -> AccessibilityCaptureService:
        """Get or create the accessibility capture service (lazy initialization)."""
        if self._accessibility_service is None:
            self._accessibility_service = AccessibilityCaptureService()
        return self._accessibility_service

    async def _handle_accessibility_action(self, action_type: str, target: dict[str, Any]) -> bool:
        """Handle actions with accessibility targets.

        This method:
        1. Captures accessibility tree if needed
        2. Finds the element by ref or selector
        3. Performs the action (click, type, focus)

        Args:
            action_type: The action type (CLICK, TYPE, FOCUS)
            target: Accessibility target config with ref or selector

        Returns:
            True if action succeeded, False otherwise
        """
        service = self._get_accessibility_service()

        # Extract target config
        ref = target.get("ref")
        role = target.get("role")
        name = target.get("name")
        name_contains = target.get("nameContains")
        is_interactive = target.get("isInteractive")
        capture_first = target.get("captureFirst", True)
        cdp_host = target.get("cdpHost", "localhost")
        cdp_port = target.get("cdpPort", 9222)

        try:
            # Capture tree if needed
            if capture_first or not service.has_snapshot:
                self.emit_log("info", f"Capturing accessibility tree from {cdp_host}:{cdp_port}")
                result = await service.capture_accessibility_tree(
                    cdp_host=cdp_host,
                    cdp_port=cdp_port,
                    interactive_only=True,
                )
                if not result.get("success"):
                    self._step_error(f"Failed to capture accessibility tree: {result.get('error')}")
                    return False

            # If we have a direct ref, use it
            if ref:
                target_ref = ref
            else:
                # Find element by selector
                self.emit_log("info", f"Finding element by selector: role={role}, name={name}")
                find_result = await service.find_elements(
                    role=role,
                    name=name,
                    name_contains=name_contains,
                    is_interactive=is_interactive,
                )
                if not find_result.get("success") or find_result.get("count", 0) == 0:
                    self._step_error("No elements found matching selector")
                    return False

                # Use the first match
                elements = find_result.get("elements", [])
                if not elements:
                    return False
                target_ref = elements[0].get("ref")
                self.emit_log("info", f"Found element: {target_ref}")

            # Perform the action via UIA/CDP ref (fastest path)
            if action_type == "CLICK":
                result = await service.click_ref(target_ref)
            elif action_type == "TYPE":
                # For TYPE actions, we need the text from the action config
                # This will be passed separately - for now just focus
                result = await service.focus_ref(target_ref)
            elif action_type == "FOCUS":
                result = await service.focus_ref(target_ref)
            else:
                self.emit_log("warning", f"Unknown accessibility action type: {action_type}")
                return False

            success = bool(result.get("success", False))

            # Fallback: if ref-based action failed, try coordinate-based click
            # using the element's bounds from the accessibility tree
            if not success and action_type == "CLICK":
                self.emit_log("info", "Ref-based click failed, falling back to coordinate click")
                bounds = await service.get_element_bounds(target_ref)
                if bounds and QONTINUI_AVAILABLE:
                    cx = bounds["x"] + bounds["width"] // 2
                    cy = bounds["y"] + bounds["height"] // 2
                    self.emit_log("info", f"Coordinate fallback: clicking at ({cx}, {cy})")
                    try:
                        from qontinui import Location

                        await self.action_executor.click_at(Location(cx, cy))
                        success = True
                    except Exception as coord_err:
                        self.emit_log("debug", f"Coordinate fallback failed: {coord_err}")

            if success:
                self.emit_log(
                    "info", f"Accessibility action {action_type} on {target_ref} succeeded"
                )
            else:
                self._step_error(
                    f"Accessibility action {action_type} on {target_ref} failed: {result.get('error')}"
                )

            return success

        except Exception as e:
            self._step_error(f"Accessibility action failed: {error_text(e)}")
            return False

    async def execute_action(self, action_data: dict[str, Any]) -> bool:
        """
        Execute a single action using ExecutionTree and UnifiedDataCollector.

        Args:
            action_data: Dictionary containing action type, id, config, etc.

        Returns:
            True if action succeeded, False otherwise
        """
        step = Step(
            name=action_data.get("name"),
            kind=str(action_data.get("type")),
            config=action_data.get("config", {}),
        )
        surrounding = current_step()
        with in_step(step):
            return await self._execute_step(action_data, step, surrounding)

    async def _execute_step(
        self, action_data: dict[str, Any], step: Step, surrounding: Step | None
    ) -> bool:
        """Execute the action that is ``step``; ``surrounding`` is the step it is inside."""
        action_type = action_data.get("type")
        action_id = action_data.get("id", f"action-{action_type}-{id(action_data)}")
        config = action_data.get("config", {})

        # Get action definition from registry
        action_def = self.get_action_definition(action_type)  # type: ignore[arg-type]

        # Extract hierarchy context from execution tree for data collection
        hierarchy_context = self._get_hierarchy_context()

        # Start data collection in UnifiedDataCollector
        if self.unified_data_collector:
            self.unified_data_collector.start_action(
                action_id=action_id,
                parent_action_id=hierarchy_context["parent_action_id"],
                workflow_id=hierarchy_context["workflow_id"],
                nesting_level=hierarchy_context["nesting_level"],
            )

        # Notify trajectory logger (captures pre-action screenshot)
        if self._pre_action_callback:
            try:
                self._pre_action_callback(action_id)
            except Exception:
                logger.debug("Pre-action callback failed", exc_info=True)

        # Start action in execution tree with metadata
        node = self.execution_tree.start_action(
            action_id,
            action_type,
            metadata={
                "action_name": step.name,
                "config": config,
                "is_expandable": action_def.is_expandable,
                "action_definition": action_def.to_dict(),
            },
        )
        self.emit_tree_event("action_started", node, None)

        # Capture start time for record creation
        start_time = time.time()
        success = False
        no_reason_given = None  # What to say about a failure that gave no reason
        after_failure = False  # A repetition that succeeded after a failed try

        try:
            self.emit_log("info", f"Executing action: {action_type}")

            if not QONTINUI_AVAILABLE or not self.action_executor:
                step.carried_out = False
                self._step_error(self._why_no_action_executor())
                return False

            # Convert action_data to Action object for library
            action = Action(
                id=action_id, type=str(action_type), config=config, base=action_data.get("base")
            )

            # Handle RUN_WORKFLOW specially - execute workflow via runner's execute_workflow
            if action_type == "RUN_WORKFLOW":
                workflow_id = config.get("workflowId")
                if workflow_id:
                    success, after_failure = await self._run_called_workflow(workflow_id, config)
                else:
                    self._step_error("RUN_WORKFLOW action missing workflowId")
                    success = False

            # Handle AI_PROMPT - execute AI prompt via Claude CLI or Gemini
            elif action_type == "AI_PROMPT":
                prompt = config.get("prompt")
                fresh_context = config.get("freshContext", True)
                timeout = config.get("timeout", 600000)
                working_directory = config.get("workingDirectory")
                output_variable = config.get("outputVariable")
                # Provider/model override (if not specified, use Claude CLI as default)
                provider = config.get("provider", "claude_cli")
                model = config.get("model")

                if not prompt:
                    self._step_error("AI_PROMPT action missing prompt")
                    success = False
                else:
                    # Route to appropriate executor based on provider
                    if provider and provider.startswith("gemini"):
                        # Use Gemini executor
                        gemini_model = model or "gemini-3-flash-preview"
                        self.emit_log(
                            "info", f"Using Gemini provider: {provider}, model: {gemini_model}"
                        )
                        result = self.gemini_executor.execute_prompt(
                            prompt=prompt,
                            provider=provider,
                            model=gemini_model,
                            working_directory=working_directory,
                            timeout=timeout,
                            max_output_tokens=config.get("maxOutputTokens", 8192),
                            temperature=config.get("temperature", 0.7),
                        )
                    else:
                        # Use Claude executor (default)
                        result = self.ai_prompt_executor.execute_prompt(
                            prompt=prompt,
                            fresh_context=fresh_context,
                            working_directory=working_directory,
                            timeout=timeout,
                            output_variable=output_variable,
                        )
                    success = result["success"]

                    # Store output in metadata for tree display
                    if result.get("output"):
                        node.metadata["ai_output"] = result["output"][:500]  # Truncate for display
                    if result.get("error"):
                        step.note_error(result["error"])

            # Handle RUN_PROMPT_SEQUENCE - execute sequence of AI prompts
            elif action_type == "RUN_PROMPT_SEQUENCE":
                sequence_id = config.get("sequenceId")
                inline_sequence = config.get("inlineSequence")
                parameter_overrides = config.get("parameterOverrides")
                working_directory = config.get("workingDirectory")
                results_directory = config.get("resultsDirectory")

                if not sequence_id and not inline_sequence:
                    self._step_error("RUN_PROMPT_SEQUENCE missing sequenceId or inlineSequence")
                    success = False
                else:
                    # Use inline sequence if provided, otherwise would look up by ID
                    sequence_config = inline_sequence if inline_sequence else {"id": sequence_id}

                    result = self.ai_prompt_executor.execute_prompt_sequence(
                        sequence_config=sequence_config,
                        parameter_overrides=parameter_overrides,
                        working_directory=working_directory,
                        results_directory=results_directory,
                    )
                    success = result["success"]
                    step.note_error(result.get("error"))
                    for prompt_step in result.get("steps", []):
                        if not prompt_step.get("success"):
                            step.note_error(prompt_step.get("error"))

                    # Store sequence results in metadata
                    node.metadata["sequence_results"] = {
                        "total_steps": len(result.get("steps", [])),
                        "failed_step": result.get("failed_step_id"),
                        "duration": result.get("total_duration_seconds"),
                    }

            # Check for accessibility target before normal action delegation
            elif action_type in ("CLICK", "TYPE", "FOCUS"):
                # Check if action has an accessibility target
                target = config.get("target", {})
                if isinstance(target, dict) and target.get("type") == "accessibility":
                    # Handle via accessibility service
                    self.emit_log("info", f"Handling {action_type} with accessibility target")
                    success = await self._handle_accessibility_action(action_type, target)

                    # For TYPE actions with accessibility targets, also type the text
                    if action_type == "TYPE" and success:
                        text = config.get("text", "")
                        if text:
                            service = self._get_accessibility_service()
                            target_ref = target.get("ref")
                            if target_ref:
                                fill_result = await service.fill_ref(
                                    target_ref, text, clear_first=config.get("clearFirst", False)
                                )
                                success = fill_result.get("success", False)
                                step.note_error(fill_result.get("error"))
                else:
                    # Normal action delegation to library
                    success = await self.action_executor.execute_action(action)
            else:
                # Normal action delegation to library
                success = await self.action_executor.execute_action(action)

            if action_type == "GO_TO_STATE" and not success:
                state_names = config.get("stateNames", [])
                state_ids = config.get("stateIds", [])
                target_state = (
                    state_names[0] if state_names else (state_ids[0] if state_ids else "unknown")
                )
                no_reason_given = f"Navigation to state '{target_state}' failed - no path found or transition execution failed"

            # Sync last_find_location from library if available
            if (
                hasattr(self.action_executor, "last_find_location")
                and self.action_executor.last_find_location
            ):
                loc = self.action_executor.last_find_location
                self._last_find_location = Location(loc[0], loc[1])  # type: ignore[assignment]
                self.emit_log(
                    "debug", f"Synced last_find_location from library: {self._last_find_location}"
                )

            # Handle GO_TO_STATE actions - record transition data
            if action_type == "GO_TO_STATE" and self.unified_data_collector:
                # Get target state from stateNames (display names) or stateIds (fallback)
                state_names = config.get("stateNames", [])
                state_ids = config.get("stateIds", [])
                target_state = (
                    state_names[0] if state_names else (state_ids[0] if state_ids else "unknown")
                )
                from_state = self.state_executor.current_state if self.state_executor else None

                transition_data = {
                    "from_state": from_state,
                    "to_state": target_state,
                    "transition_type": "navigation",
                    "success": success,
                }
                self.unified_data_collector.record_transition(transition_data)

            # Handle RUN_WORKFLOW actions - add workflow name to metadata
            if action_type == "RUN_WORKFLOW" and self.unified_data_collector:
                workflow_id = config.get("workflowId")
                if workflow_id:
                    workflow_name = workflow_id
                    if workflow_id in self.workflows:
                        workflow_data = self.workflows[workflow_id]
                        if isinstance(workflow_data, dict):
                            workflow_name = workflow_data.get("name", workflow_id)

                    self.unified_data_collector.record_workflow_execution(
                        workflow_name=workflow_name,
                        workflow_status="success" if success else "failed",
                    )

        except Exception as e:
            success = False
            step.note_error(error_text(e))
            self.emit_log("error", f"Action failed with exception: {e}")

        finally:
            if not success and current_run_is_over():
                no_reason_given = no_reason_given or "The run ended before the step was done."
            if not success:
                step.config = self._configurations_inside(config)
            error_message = None if success else step.failure_text(no_reason_given)

            # Capture end time
            end_time = time.time()

            # Enrich FIND action config with human-readable image names
            if action_type == "FIND":
                config = self._enrich_find_action_config(config)
                node.metadata["config"] = config

            # Create ActionExecutionRecord with UnifiedDataCollector
            if self.unified_data_collector:
                record = self.unified_data_collector.create_record(
                    action_type=action_type,
                    config=config,
                    start_time=start_time,
                    end_time=end_time,
                    success=success,
                    error_message=error_message,
                    retry_count=0,
                    metadata={"action_definition": action_def.to_dict()},
                )

                # Enrich ExecutionNode metadata with record data
                node.metadata.update({"execution_record": record.to_tree_event_data()})

            # End action in execution tree
            self.execution_tree.end_action(action_id, success=success, error=error_message)
            if after_failure and node.children[-1].status == "success":
                # The tree fails an action with a failed child: here a try before the success.
                node.status, node.error = "success", None

            self._announce_step_end(step, surrounding, node, error_message)

            # Emit activity timeline capture (screenpipe-inspired post-action capture)
            self._emit_capture_for_action(action_type, success)

        return success

    def _configurations_inside(self, config: Any) -> list[Any]:
        """A step's configuration, and those of the actions and workflows it names.

        A LOOP, for one, holds only the ids of its actions, and reports their errors.
        """
        named: dict[str, list[Any]] = {}
        for workflow_id, workflow in list(self.workflows.items()):
            actions = workflow.get("actions") if isinstance(workflow, dict) else workflow
            if not isinstance(actions, list):
                continue
            own = [a for a in actions if isinstance(a, dict)]
            named.setdefault(workflow_id, []).extend(a.get("config") for a in own)
            for action in own:
                named.setdefault(str(action.get("id")), []).append(action.get("config"))

        found: list[Any] = []
        waiting = [config]
        while waiting:
            value = waiting.pop()
            if isinstance(value, dict):
                waiting.extend(value.values())
            elif isinstance(value, list | tuple):
                waiting.extend(value)
            elif isinstance(value, str) and value in named:
                inside = named.pop(value)  # Once each: a workflow can call itself.
                found.extend(inside)
                waiting.extend(inside)
        return [config, *found]

    def _why_no_action_executor(self) -> str:
        if not QONTINUI_AVAILABLE:
            return "The qontinui library is not available."
        why = self.no_action_executor_reason or "it gave no reason."
        return f"The library's action executor did not start: {why}"

    def _announce_step_end(
        self, step: Step, surrounding: Step | None, node: Any, error_message: str | None
    ) -> None:
        """Send the event that ends a step, and note its failure where it belongs.

        ``error_message`` is ``None`` for a step that succeeded.
        """
        event_type = "action_completed" if error_message is None else "action_failed"
        run = current_run()
        # Counted and sent in one go: the run's end counts the steps announced before it.
        with run.lock if run else contextlib.nullcontext():
            number = run.end_step(step.carried_out) if run else None
            if error_message is not None:
                failure = step.failed(number, error_message)
                if surrounding is not None:
                    surrounding.note_failure(failure)
                elif run is not None:
                    run.note_failure(failure)
            self.emit_tree_event(event_type, node, {"step_number": number} if run else None)

    async def _run_called_workflow(
        self, workflow_id: str, config: dict[str, Any]
    ) -> tuple[bool, bool]:
        """Run the workflow that a RUN_WORKFLOW calls as often as its ``repetition`` says.

        ``maxRepeats`` comes on top of the first run. With ``untilSuccess`` the first success
        ends it and decides. Without that every run has to succeed, and a failed one does not
        end it, as a failed action ends no workflow here. A stop makes it fail.

        Args:
            workflow_id: ID of the called workflow
            config: The action's config. qontinui-web's exporter calls the setting
                ``workflowRepetition``, the format calls it ``repetition``.

        Returns:
            Whether the call succeeded, and whether it did so after a failed try

        Raises:
            ValueError: If the setting cannot be followed
            WorkflowNestingError: If workflows are nested too deeply
        """
        name = "workflowRepetition" if config.get("repetition") is None else "repetition"
        repetition = config.get(name)
        if repetition is not None and not isinstance(repetition, dict):
            raise ValueError(f"{name}: should be an object")

        repeats, delay, until_success = 0, 0, False
        if repetition and repetition.get("enabled"):
            if repetition.get("maxRepeats") is None:
                raise ValueError(f"{name}.maxRepeats: is missing")
            repeats = self._whole_number(name, repetition, "maxRepeats")
            delay = self._whole_number(name, repetition, "delay")
            until_success = bool(repetition.get("untilSuccess"))

        success = await self.execute_workflow(workflow_id)
        after_failure = False
        for _ in range(repeats):
            if (until_success and success) or not self._wait_while_running(delay / 1000):
                break
            again = await self.execute_workflow(workflow_id)
            after_failure = until_success and again
            success = again if until_success else success and again
        if repeats and not self._may_go_on(current_run()):
            return False, False  # The end of the run may have left out repeats.
        return success, after_failure

    @staticmethod
    def _whole_number(name: str, repetition: dict[str, Any], setting: str) -> int:
        """A count or a delay of a repetition: 0 or more, and 0 when it is not set."""
        value = repetition.get(setting)
        if value is None:
            return 0
        if (
            isinstance(value, bool)
            or not isinstance(value, int | float)
            or value < 0
            or value % 1 != 0
        ):
            # Without the value: the log would quote it.
            raise ValueError(f"{name}.{setting}: should be a whole number, 0 or more")
        return int(value)

    def _wait_while_running(self, seconds: float) -> bool:
        """Wait, but not past the end of the run. Returns whether it still goes on."""
        run = current_run()
        end = time.monotonic() + seconds
        while self._may_go_on(run) and not _too_deep():
            left = end - time.monotonic()
            if left <= 0:
                return True
            time.sleep(min(left, 0.1))
        return False

    async def execute_workflow(
        self, workflow_id: str, transition_context: dict | None = None
    ) -> bool:
        """
        Execute a workflow and return success status.

        Args:
            workflow_id: ID of workflow to execute
            transition_context: Optional transition metadata

        Returns:
            True if workflow succeeded, False otherwise
        """
        try:
            # If transition context provided, create a transition node
            if transition_context:
                transition_id = transition_context.get("transition_id", f"transition-{time.time()}")
                transition_name = transition_context.get("transition_name", "Transition")

                # Start transition node
                trans_node = self.execution_tree.start_transition(
                    transition_id,
                    transition_name,
                    metadata={
                        "transition_type": transition_context.get("transition_type"),
                        "target_states": transition_context.get("target_states", []),
                        "source_state": transition_context.get("source_state"),
                        "is_expandable": True,
                    },
                )
                self.emit_tree_event("transition_started", trans_node, None)

                try:
                    # Execute workflow under this transition
                    success = await self._execute_workflow_internal(workflow_id)

                    # End transition node
                    self.execution_tree.end_transition(transition_id, success=success)
                    self.emit_tree_event(
                        "transition_completed" if success else "transition_failed", trans_node, None
                    )

                    return success
                except Exception as e:
                    # End transition with failure
                    self.execution_tree.end_transition(transition_id, success=False, error=str(e))
                    self.emit_tree_event("transition_failed", trans_node, {"error": str(e)})
                    raise
            else:
                # No transition context - execute workflow normally
                return await self._execute_workflow_internal(workflow_id)
        except Exception as e:
            self.emit_log("error", f"Workflow execution failed: {e}")
            note_problem(plain(error_text(e)))
            return False

    def _may_go_on(self, run: Run | None) -> bool:
        """Whether a workflow may start its next step: its run says so, if it has one."""
        return self.is_running if run is None else not run.over

    def _find_workflow(self, workflow_id: str) -> tuple[str, Any]:
        """The id and the data of a loaded workflow, asked for by its id or its name."""
        if workflow_id in self.workflows:
            return workflow_id, self.workflows[workflow_id]
        for wf_id, wf_data in self.workflows.items():
            if isinstance(wf_data, dict) and wf_data.get("name") == workflow_id:
                self.emit_log("debug", f"Found workflow '{workflow_id}' by name (id: {wf_id})")
                return wf_id, wf_data
        return workflow_id, None

    def workflow_name(self, workflow_id: str) -> str:
        """The name of a loaded workflow; what was asked for if it has none."""
        _, data = self._find_workflow(workflow_id)
        name = data.get("name") if isinstance(data, dict) else None
        return str(name or workflow_id)

    async def _execute_workflow_internal(self, workflow_id: str) -> bool:
        """
        Internal workflow execution using ExecutionTree for tracking.

        Args:
            workflow_id: ID of workflow to execute

        Returns:
            True if workflow succeeded, False otherwise

        Raises:
            WorkflowNestingError: If workflows are nested too deeply
        """
        nesting = _nesting.get() or _Nesting()
        if nesting.depth >= MAX_NESTED_WORKFLOWS and nesting.error is None:
            nesting.error = WorkflowNestingError(
                f"Workflows are nested more than {MAX_NESTED_WORKFLOWS} deep: "
                f"'{workflow_id}' is not started. Does a workflow call itself?"
            )
            run = current_run()
            if run is not None:
                # It skips steps, so it is why the run failed, whatever failed before.
                run.note_problem(str(nesting.error))
        if nesting.error is not None:
            raise nesting.error

        token = _nesting.set(nesting)
        nesting.depth += 1
        try:
            return await self._run_workflow_actions(workflow_id)
        finally:
            nesting.depth -= 1
            _nesting.reset(token)

    async def _run_workflow_actions(self, workflow_id: str) -> bool:
        """Run the actions of a workflow, one after the other. Returns whether all succeeded."""
        run = current_run()
        if run is not None and run.over:
            return False

        # Get workflow data
        workflow_name = workflow_id
        is_inline = False

        # Check if called from within an action (inline workflow)
        current_node = self.execution_tree.current
        if current_node and current_node.node_type == "action":
            is_inline = True
            self.emit_log("debug", f"Workflow {workflow_id} called from action, marking as inline")

        actual_workflow_id, workflow_data = self._find_workflow(workflow_id)

        if workflow_data is not None:
            if isinstance(workflow_data, dict):
                actions = workflow_data.get("actions", [])
                workflow_name = workflow_data.get("name", actual_workflow_id)
            else:
                actions = workflow_data
        # Fallback to registry for inline workflows
        elif QONTINUI_AVAILABLE:
            actions = registry.get_workflow(workflow_id)
            if actions is None:
                self.emit_log("error", f"Workflow {workflow_id} not found")
                note_problem(f"The configuration has no workflow '{workflow_id}'.")
                return False
            workflow_name = (
                registry.get_workflow_name(workflow_id)  # type: ignore[assignment]
                if hasattr(registry, "get_workflow_name")
                else workflow_id
            )
            is_inline = True
            # Cache it locally
            self.workflows[workflow_id] = {"actions": actions, "name": workflow_name}
            self.emit_log("debug", f"Loaded inline workflow {workflow_id} from registry")
        else:
            # Without the library no workflow is read from the configuration.
            self.emit_log("error", f"Workflow {workflow_id} not found")
            note_problem(f"No step was carried out: {self._why_no_action_executor()}")
            return False

        # Start workflow in execution tree
        node = self.execution_tree.start_workflow(
            actual_workflow_id, workflow_name, is_inline=is_inline
        )
        self.emit_tree_event("workflow_started", node, None)

        success = True
        cut_short = None

        try:
            for position, action in enumerate(actions, start=1):
                # Check for pause - wait until resumed or stopped
                while self._is_paused and self._may_go_on(run):
                    if self._pause_event:
                        # Wait on the event with a timeout so we can check for a stop
                        self._pause_event.wait(timeout=0.5)
                    else:
                        # Fallback: poll if no event is set
                        import time as time_module

                        time_module.sleep(0.1)

                if not self._may_go_on(run):
                    success = False
                    cut_short = "Stopped before its last step."
                    break

                # Execute action and track success, but always continue
                action_success = await self.execute_action(action)

                if not action_success:
                    success = False
                    self.emit_log(
                        "debug", "Action failed, continuing workflow (resilient automation)"
                    )
                    if _too_deep():
                        break

                # Small delay between actions. Not after a run's last step: a stop in it
                # would end a run as cancelled that has done everything.
                if run is not None and position == len(actions) and current_step() is None:
                    break
                if run is not None:
                    run.pause_between_steps(self.pause_between_steps_seconds)
                else:
                    time.sleep(self.pause_between_steps_seconds)

            # End workflow with success status
            self.execution_tree.end_workflow(actual_workflow_id, success=success, error=cut_short)
            self.emit_tree_event("workflow_completed" if success else "workflow_failed", node, None)

        except Exception as e:
            # End workflow with failure status
            problem = plain(error_text(e))
            note_problem(problem)
            self.execution_tree.end_workflow(actual_workflow_id, success=False, error=problem)
            self.emit_tree_event("workflow_failed", node, {"error": problem})
            success = False

        return success

    def _get_hierarchy_context(self) -> dict[str, Any]:
        """
        Extract hierarchy context for data collection.

        Returns:
            Dictionary with parent_action_id, workflow_id, nesting_level
        """
        if not self.execution_tree or not self.execution_tree.current:
            return {"parent_action_id": None, "workflow_id": None, "nesting_level": 0}

        current = self.execution_tree.current
        parent_action_id = current.id

        # Find workflow by traversing up the tree
        workflow_id = None
        node = current
        while node:
            if node.node_type == "workflow":
                workflow_id = node.id
                break
            node = node.parent

        nesting_level = current.get_depth() + 1

        return {
            "parent_action_id": parent_action_id,
            "workflow_id": workflow_id,
            "nesting_level": nesting_level,
        }

    def _enrich_find_action_config(self, config: dict[str, Any]) -> dict[str, Any]:
        """
        Enrich FIND action config with human-readable image names.

        Args:
            config: Original action config

        Returns:
            Enriched config with image names
        """
        config_copy = None

        # Check for imageId at root level
        if "imageId" in config:
            image_id = config.get("imageId")
            image_name = self.get_image_name(image_id)  # type: ignore[arg-type]
            if image_name:
                config_copy = config.copy() if config_copy is None else config_copy
                config_copy["imageName"] = image_name

        # Check for imageId nested in target object
        target = config.get("target")
        if isinstance(target, dict):
            if "imageId" in target:
                image_id = target.get("imageId")
                image_name = self.get_image_name(image_id)  # type: ignore[arg-type]
                if image_name:
                    config_copy = config.copy() if config_copy is None else config_copy
                    target_copy = (
                        config_copy.get("target", {}).copy()
                        if isinstance(config_copy.get("target"), dict)
                        else {}
                    )
                    target_copy["imageName"] = image_name
                    config_copy["target"] = target_copy
                    config_copy["imageName"] = image_name

            # Handle multiple images in target
            if "imageIds" in target:
                image_ids = target.get("imageIds", [])
                image_names = [self.get_image_name(img_id) for img_id in image_ids]
                image_names = [name for name in image_names if name]
                if image_names:
                    config_copy = config.copy() if config_copy is None else config_copy
                    target_copy = (
                        config_copy.get("target", {}).copy()
                        if isinstance(config_copy.get("target"), dict)
                        else {}
                    )
                    target_copy["imageNames"] = image_names
                    config_copy["target"] = target_copy
                    config_copy["imageNames"] = image_names
                    config_copy["imageName"] = ", ".join(image_names)  # type: ignore[arg-type]

        # Handle multiple images at root level
        if "imageIds" in config:
            image_ids = config.get("imageIds", [])
            image_names = [self.get_image_name(img_id) for img_id in image_ids]
            image_names = [name for name in image_names if name]
            if image_names:
                config_copy = config.copy() if config_copy is None else config_copy
                config_copy["imageNames"] = image_names
                config_copy["imageName"] = ", ".join(image_names)  # type: ignore[arg-type]

        # Use enriched config if we made changes
        if config_copy:
            return config_copy
        return config

    def reset_navigation_state(self) -> bool:
        """
        Reset navigation state to initial conditions.

        Returns:
            True if reset successful, False otherwise
        """
        if not QONTINUI_AVAILABLE:
            return False

        try:
            reset_success = navigation_api.reset_to_initial_state()
            if reset_success:
                self.emit_log("info", "Navigation state reset to initial conditions")
            else:
                self.emit_log("warning", "Failed to reset navigation state")
            return reset_success
        except Exception as e:
            self.emit_log("warning", f"Error resetting navigation state: {e}")
            return False

    def get_last_find_location(self) -> Any | None:
        """
        Get location of most recent FIND result.

        Returns:
            Location object or None
        """
        return self._last_find_location

    def set_running(self, is_running: bool):
        """
        Set running state.

        Args:
            is_running: True to set running, False to stop
        """
        self.is_running = is_running

    def set_paused(self, is_paused: bool):
        """
        Set paused state.

        Args:
            is_paused: True to pause, False to resume
        """
        self._is_paused = is_paused

    def set_pause_event(self, pause_event):
        """
        Set the pause event for synchronization.

        Args:
            pause_event: threading.Event object from executor
        """
        self._pause_event = pause_event
