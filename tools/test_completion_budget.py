"""Check completion replay and timing reports for capped responses."""

from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, call, patch

from check_goland_completion import (
    COMPLETION, Comparison, CompletionBudget, CompletionCorpus, DocumentText, ExpectedCompletion, Query,
    completion_items, lsp_range,
)
from compare_completion import CaseMeasurements, common_summary


IMPORT_PATH = "example.test/budget/exports"


def item(label, order, *, imported=False, end=6):
    result = {
        "label": label, "sortText": f"{order:04}",
        "textEdit": {"newText": label, "range": lsp_range((0, 0, 0, end))},
    }
    if imported:
        result["data"] = {"pending_import": {"path": IMPORT_PATH}}
    return result


def expected(budget=None):
    row = {"id": "budget", "kind": "scope", "identifierEnd": [0, 6], "selectedIndex": 0, "candidates": []}
    if budget is not None:
        row["completionBudget"] = budget
    source = DocumentText("Budget\n")
    query = Query(row, Path(__file__).resolve(), source, [], source, (0, 6), CompletionBudget.from_fixture(row))
    corpus = SimpleNamespace(origin=lambda _: None)
    return ExpectedCompletion(corpus, query)


def capture(items):
    return {"isIncomplete": True, "items": items}


def budget(protected):
    return {"protected": protected, "retrigger": {"suffix": "Recovered", "label": "BudgetRecovered",
                                                "importPath": IMPORT_PATH}}


class CompletionReplayTests(unittest.TestCase):
    def test_package_discovery_uses_the_host_executable_for_both_commands(self):
        corpus = SimpleNamespace(root=Path("."), data={"sdk": {"openFiles": []}})
        env = {"GOROOT": "go sdk", "GOOS": "windows", "GOARCH": "amd64"}
        for host, binary in [("posix", "go"), ("nt", "go.exe")]:
            with (
                self.subTest(host=host),
                patch("check_goland_completion.os", SimpleNamespace(name=host)),
                patch("subprocess.check_output", side_effect=["cache", "example.test/p"]) as run,
            ):
                CompletionCorpus.load_active_packages(corpus, env.copy(), timeout=5)
                go = str(Path(env["GOROOT"]) / "bin" / binary)
                options = dict(cwd=corpus.root, env=env, encoding="utf-8", timeout=5)
                self.assertEqual(run.call_args_list, [
                    call([go, "env", "GOMODCACHE"], **options),
                    call([go, "list", "-e", "-deps", "-test", "./..."], **options),
                ])


class CompletionBudgetTests(unittest.TestCase):
    def test_array_null_and_completion_list_preserve_completeness(self):
        candidate = item("BudgetLocal", 0)
        for response, incomplete, elements in (
            (None, False, []), ([candidate], False, [candidate]),
            ({"isIncomplete": False, "items": [candidate]}, False, [candidate]),
            (capture([candidate]), True, [candidate]),
        ):
            with self.subTest(response=response):
                items = completion_items(response)
                self.assertEqual(items.is_incomplete, incomplete)
                self.assertEqual(items, elements)
        for response in (
            {"items": []}, {"isIncomplete": 1, "items": []}, capture({}), capture([None]),
            {**capture([]), "itemDefaults": {"editRange": lsp_range((0, 0, 0, 6))}},
        ):
            with self.subTest(response=response), self.assertRaises(ValueError):
                completion_items(response)

    def test_ordinary_fixture_still_requires_complete_and_valid_edits(self):
        check, client = expected(), Mock()
        client.wait_response.return_value = {"result": []}
        self.assertTrue(check.request(client).matched)
        client.wait_response.return_value = {"result": capture([])}
        self.assertEqual(check.request(client).failures[0]["category"], "unexpected_incomplete_completion")
        client.wait_response.return_value = {"result": capture([item("BadRange", 0, end=9)])}
        self.assertEqual(check.request(client).failures[0]["category"], "invalid_completion_result_or_edits")

    def test_budget_verifies_retained_items_determinism_and_retrigger(self):
        protected = ["BudgetLocal", "BudgetSamePackage", "BudgetDot"]
        check, client, buffers = expected(budget(protected)), Mock(), Mock()
        items = [item(label, i) for i, label in enumerate(protected)]
        items.extend(item(f"BudgetAuto{i:04}", i, imported=True) for i in range(len(protected), 1000))
        client.wait_response.return_value = {"result": capture(items)}
        recovered = item("BudgetRecovered", 0, imported=True, end=15)
        client.request.side_effect = [capture(items), [recovered]]
        comparison = check.request(client, buffers=buffers)
        self.assertTrue(comparison.matched, comparison.failures)
        self.assertTrue(comparison.is_incomplete)
        self.assertEqual(comparison.rs_gopls["budget"]["unimported_count"], 997)
        method, = client.request.call_args.args
        self.assertEqual(method, COMPLETION)
        self.assertEqual(client.request.call_args.kwargs["context"], {"triggerKind": 3})
        self.assertEqual(client.request.call_args.kwargs["position"], {"line": 0, "character": 15})
        self.assertEqual([call.args[1:] for call in buffers.edit.call_args_list], [
            ((0, 6, 0, 6), "Recovered"), ((0, 6, 0, 15), ""),
        ])

        client.request.side_effect = [capture(items[::-1]), []]
        self.assertEqual([failure["category"] for failure in check.request(client, buffers=buffers).failures], [
            "unstable_truncated_order", "missing_retrigger_candidate",
        ])

    def test_budget_protects_more_than_a_thousand_items(self):
        protected = [f"BudgetLocal{i:04}" for i in range(1001)]
        check, client = expected(budget(protected)), Mock()
        items = [item(label, i) for i, label in enumerate(protected)]
        client.wait_response.return_value = {"result": capture(items)}
        self.assertTrue(check.request(client).matched)
        client.wait_response.return_value = {"result": capture(items[:-1])}
        self.assertEqual(check.request(client).failures[0]["category"], "incorrect_completion_budget")

    def test_benchmark_reports_truncated_timing_separately(self):
        measurements = CaseMeasurements({"firstMs": 20.0})
        measurements.record(Comparison({}, {}, [], [], 40.0, None), "first")
        measurements.record(Comparison({}, {}, [], [], 8.0, None, is_incomplete=True), "first")
        measurements.record(Comparison({}, {}, ["invalid edit"], [], 6.0, None, is_incomplete=True), "first")
        stats = common_summary([vars(measurements)])["first"]
        self.assertEqual((stats["samples"], stats["matched"], stats["truncated"]), (3, 1, 2))
        self.assertEqual(stats["rs_gopls"]["p50_ms"], 40.0)
        self.assertEqual(stats["rs_gopls_truncated"]["p50_ms"], 8.0)
        self.assertEqual(stats["rs_gopls_truncated"]["count"], 1)


if __name__ == "__main__":
    unittest.main()
