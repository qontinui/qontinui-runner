"""A step that navigates, with the library itself calling the bridge.

In a file of its own: the library has to be imported while no other test has put the
inert one of ``run_harness`` in its place.
"""

from __future__ import annotations

from types import SimpleNamespace

import pytest
from run_harness import Bridge, Wire, bridge_modules, configuration, step, verdict


def test_the_library_itself_navigates_inside_a_run(tmp_path):
    library = pytest.importorskip("qontinui.multistate_integration.enhanced_transition_executor")
    with bridge_modules() as modules:
        bridge = Bridge(modules, Wire(), tmp_path)
        try:
            way = {"id": "way", "name": "Way", "actions": [step("w1"), step("w2")]}
            bridge.load(
                configuration(
                    step("a", "Open"),
                    step("go", "Go to cart", "GO_TO_STATE", stateIds=["s2"]),
                    step("c", "Close"),
                    workflows=[way],
                )
            )
            cart = SimpleNamespace(
                name="Cart", incoming_transitions=[SimpleNamespace(workflow_ids=["way"])]
            )
            memory = SimpleNamespace(state_service=SimpleNamespace(get_state=lambda _id: cart))
            transitions = library.EnhancedTransitionExecutor(
                memory, multistate_adapter=SimpleNamespace(), workflow_executor=bridge.executor
            )
            bridge.library.steps["go"] = lambda: transitions._execute_single_incoming(2, None)
            bridge.start()

            assert verdict(bridge.only_end()) == ("completed", True)
            assert bridge.library.done == ["a", "w1", "w2", "go", "c"]
        finally:
            bridge.close()
