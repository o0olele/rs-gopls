#!/usr/bin/env python3
"""Compare rs-gopls symbol latency with saved GoLand timings."""

from __future__ import annotations

import argparse
from contextlib import contextmanager
from dataclasses import dataclass
import json
import math
from pathlib import Path
import subprocess
import sys
import time

from check_goland_symbols import (
    DOCUMENT, WORKSPACE, SymbolCorpus, go_environment, initialize_symbols, read_symbol_json,
)
from compare_definitions import LspClient, executable
from compare_hover_and_signature import percentile, sha256_file
from compare_workspace_definitions import MEMORY_INTERVAL_SECONDS, WorkingSetSampler


START = {"line": 0, "character": 0}
READY_QUERY = "rsGoplsBenchmarkIndexReady"
DOCUMENT_LANE, WORKSPACE_LANE = "documentSymbol", "workspaceSymbol"


@dataclass(frozen=True)
class Case:
    request: str
    id: str
    edit_file: str
    query: str | None = None

    @property
    def key(self):
        return self.request, self.id

    def lsp_request(self, corpus):
        if self.request == DOCUMENT_LANE:
            return DOCUMENT, {"textDocument": {"uri": corpus.path(self.id).as_uri()}}
        return WORKSPACE, {"query": self.query}


def elapsed_ms(started):
    return (time.perf_counter_ns() - started) / 1_000_000


def summarize(samples):
    return {
        "count": len(samples),
        "p50_ms": percentile(samples, 0.50),
        "p95_ms": percentile(samples, 0.95),
    }


def memory_result(sampler):
    measurements = sampler.finish()
    if not measurements["process_tree_sample_count"]:
        raise RuntimeError(f"working set sampler did not capture process {sampler.pid}")
    return {
        "pid": sampler.pid,
        "parent_peak_mib": round(measurements["parent_sampled_peak_working_set_bytes"] / 2**20, 2),
        "process_tree_peak_mib": round(measurements["process_tree_sampled_peak_working_set_bytes"] / 2**20, 2),
        "os_lifetime_parent_peak_mib": round(measurements["parent_peak_working_set_bytes"] / 2**20, 2),
        "samples": measurements["process_tree_sample_count"],
        "sampled_child_executables": measurements["sampled_child_executables"],
    }


def cases_for(corpus):
    return [
        *(Case(DOCUMENT_LANE, relative, relative) for relative in corpus.outlines),
        *(Case(WORKSPACE_LANE, case_id, row["editFile"], row["query"])
          for case_id, (row, _) in corpus.queries.items()),
    ]


def load_goland_bench(path, corpus, cases):
    bench = read_symbol_json(path)
    for key in ("schemaVersion", "project", "root", "revision", "build", "sdk",
                "scope", "context", "outlineMode", "editPrefix"):
        if bench[key] != corpus.data[key]:
            raise ValueError(f"{path} and symbol fixture disagree on {key}")
    case_timings = {(row["request"], row["id"]): row for row in bench["cases"]}
    if list(case_timings) != [case.key for case in cases] or len(case_timings) != len(bench["cases"]):
        raise ValueError("GoLand timings must cover the same cases in the captured order")
    warmup, iterations = bench["warmupRuns"], bench["sampleRuns"]
    if not isinstance(warmup, int) or not isinstance(iterations, int) or min(warmup, iterations) < 1:
        raise ValueError(f"invalid GoLand warmup/sample counts {warmup}/{iterations}")

    # When captures were repeated, pair the timings with the corresponding full
    # results and verify that the checked-in fixture is still the same corpus.
    timed_path = path.with_name(path.name.removesuffix("-bench.json") + "-timed.json")
    if not timed_path.is_file():
        timed_path = path.with_name(path.name.removesuffix("-bench.json") + ".json")
    timed = read_symbol_json(timed_path)
    captured_outlines = [(row["path"], row["structure"]) for row in corpus.data["outlines"]]
    if ([(row["path"], row["structure"]) for row in timed["outlines"]] != captured_outlines or
            timed["queries"] != corpus.data["queries"] or timed["sdk"] != bench["sdk"]):
        raise ValueError(f"{timed_path} does not match the checked-in GoLand navigation results")
    for case in cases:
        row = case_timings[case.key]
        expected = (corpus.outlines[case.id][0]["structure"] if case.request == DOCUMENT_LANE
                    else corpus.queries[case.id][0]["results"])
        if (row["query"], row["editFile"], row["resultCount"]) != (case.query, case.edit_file, len(expected)):
            raise ValueError(f"GoLand timing metadata does not match {case.key}")
        if len(row["timingsMs"]) != iterations or any(
            not math.isfinite(ms) or ms <= 0 for ms in (row["firstMs"], row["afterEditFirstMs"], *row["timingsMs"])
        ):
            raise ValueError(f"GoLand timings are incomplete for {case.key}")
    return bench, case_timings, timed_path


@contextmanager
def sampled_lsp(args, corpus, env):
    started = time.perf_counter_ns()
    client = LspClient([args.server], corpus.root, args.timeout, environment=env)
    sampler = WorkingSetSampler(client.process.pid)
    try:
        initialize_symbols(client, corpus, True)
        yield client, started, sampler
        client.shutdown()
    finally:
        sampler.finish()
        client.close()


def measure_ready(args, corpus, cases, warmup, iterations, env, goland_pid):
    timings, baselines, differences = {}, {}, {}
    requests = {case.key: case.lsp_request(corpus) for case in cases}
    opened = set(corpus.data["sdk"]["openFiles"])
    versions = dict.fromkeys(opened, 1)
    prefix = corpus.data["editPrefix"]
    if not prefix.endswith("\n") or "\r" in prefix:
        raise ValueError("expected a GoLand buffer edit consisting of complete LF lines")
    lines_added = prefix.count("\n")

    def validate(case, result, delta=0):
        if case.request == DOCUMENT_LANE:
            corpus.check_document(case.id, result, lines=delta)
            if case.key not in differences:
                differences[case.key] = corpus.document_differences(case.id)
        else:
            actual = corpus.check_workspace(
                case.id, result, edited_file=case.edit_file, lines=delta, baseline=baselines.get(case.key),
            )
            if case.key not in baselines:
                baselines[case.key] = actual
                differences[case.key] = corpus.workspace_differences(case.id, actual)

    def measure(client, case, delta=0):
        method, params = requests[case.key]
        started = time.perf_counter_ns()
        result = client.request(method, **params)
        elapsed = elapsed_ms(started)
        validate(case, result, delta)
        return elapsed

    goland_sampler = WorkingSetSampler(goland_pid) if goland_pid is not None else None
    try:
        with sampled_lsp(args, corpus, env) as (client, _, sampler):
            if client.request(WORKSPACE, query=READY_QUERY) != []:
                raise ValueError("the index readiness query unexpectedly matched project symbols")
            for case in cases:
                timings[case.key] = {"firstMs": measure(client, case)}
            for case in cases:
                method, params = requests[case.key]
                for _ in range(warmup):
                    validate(case, client.request(method, **params))
                timings[case.key]["timingsMs"] = [measure(client, case) for _ in range(iterations)]
                relative = case.edit_file
                path = corpus.path(relative)
                if relative not in opened:
                    client.open_document(path, corpus.source(relative).raw)
                    versions[relative] = 1
                versions[relative] += 1
                client.change_document_range(path, versions[relative], START, START, prefix)
                timings[case.key]["afterEditFirstMs"] = measure(client, case, lines_added)
                versions[relative] += 1
                client.change_document_range(
                    path, versions[relative], START, {"line": lines_added, "character": 0}, "",
                )
                if relative not in opened:
                    client.close_document(path)
                validate(case, client.request(method, **params))
            return timings, differences, memory_result(sampler), (
                memory_result(goland_sampler) if goland_sampler is not None else None
            )
    finally:
        if goland_sampler is not None:
            goland_sampler.finish()


def latency_summary(cases, timings):
    return {
        "first": summarize([timings[case.key]["firstMs"] for case in cases]),
        "warm": summarize([ms for case in cases for ms in timings[case.key]["timingsMs"]]),
        "after_edit": summarize([timings[case.key]["afterEditFirstMs"] for case in cases]),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=executable)
    parser.add_argument("--workspace", type=Path, required=True)
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--goland-bench", type=Path, required=True)
    parser.add_argument("--goland-pid", type=int, help="optionally sample a running IDE process")
    parser.add_argument("--timeout", type=float, default=90)
    parser.add_argument("--json", dest="json_out", type=Path, required=True)
    args = parser.parse_args()
    if sys.platform != "win32":
        parser.error("the symbol benchmark uses the Windows GoLand and working set sampler")
    if not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("--timeout must be positive and finite")
    if args.goland_pid is not None and args.goland_pid <= 0:
        parser.error("--goland-pid must be positive")
    try:
        corpus = SymbolCorpus(args.workspace, args.fixture)
        env, go_version = go_environment(corpus, args.timeout)
        env["RS_GOPLS_BENCHMARK"] = "1"
        cases = cases_for(corpus)
        bench, goland_times, timed_path = load_goland_bench(args.goland_bench, corpus, cases)
        rs_times, differences, rs_memory, goland_memory = measure_ready(
            args, corpus, cases, bench["warmupRuns"], bench["sampleRuns"], env, args.goland_pid,
        )
        common = [case for case in cases if not differences[case.key]["reasons"]]
        report = {
            "workspace": str(corpus.root), "revision": corpus.data["revision"], "go_version": go_version,
            "server": str(args.server), "server_sha256": sha256_file(args.server),
            "goland_build": corpus.data["build"],
            "goland_timings": str(args.goland_bench.resolve()), "goland_results": str(timed_path.resolve()),
            "sdk": corpus.data["sdk"], "scope": corpus.data["scope"], "context": corpus.data["context"],
            "warmup_runs": bench["warmupRuns"], "sample_runs": bench["sampleRuns"],
            "edit_prefix": corpus.data["editPrefix"],
            "ready_conditions": {
                "rs_gopls": "test-inclusive package graph and symbol index ready; stdio request through JSON response",
                "goland": "smart mode; navigation call through full range extraction without UI rendering",
                "repeat": "same input after warmups; no on-disk edits; LSP document cache applies to open buffers",
            },
            "working_set": {
                "sample_interval_ms": MEMORY_INTERVAL_SECONDS * 1000,
                "rs_gopls_ready_session": rs_memory, "goland_concurrent_reference": goland_memory,
            },
            "common": {
                lane: {
                    "case_ids": [case.id for case in common if case.request == lane],
                    "goland": latency_summary([case for case in common if case.request == lane], goland_times),
                    "rs_gopls": latency_summary([case for case in common if case.request == lane], rs_times),
                }
                for lane in (DOCUMENT_LANE, WORKSPACE_LANE)
            },
            "cases": [{
                "request": case.request, "id": case.id, "query": case.query, "edit_file": case.edit_file,
                "goland": goland_times[case.key], "rs_gopls": rs_times[case.key],
                "differences": differences[case.key],
            } for case in cases],
        }
        args.json_out.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        print(f"PASS {corpus.project}: {len(common)}/{len(cases)} common cases, {len(cases) - len(common)} with differences")
        print(args.json_out.resolve())
    except (KeyError, OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
        print(f"FAIL {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
