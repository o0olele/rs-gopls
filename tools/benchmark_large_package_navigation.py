#!/usr/bin/env python3
"""Replay exact navigation and concurrent hover over a large synthetic Go package."""

import argparse
import hashlib
import json
import math
import os
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

from lsp_harness import LspClient, WORKSPACE_ENVIRONMENT, executable, path_from_uri, site, write


IMPLEMENTATION = "textDocument/implementation"
REFERENCES = "textDocument/references"
REPEAT_REFERENCE_PREFIX = "repeat-reference-"
HOVER = "textDocument/hover"
FILE_COUNT = 640
RECEIVERS = 8
USES = 12
HOT_BYTES = 4 * 1024 * 1024 + 256 * 1024


def fixture(root):
    write(root / "go.mod", "module example.test/large-navigation\n\ngo 1.22\n")
    api = write(root / "api/api.go", """package api

type Contract interface {
    Probe(int) int
    Seal() int
}

func exercise(value Contract) int { return value.Probe(1) }
""")
    wide = root / "wide"
    uses = []
    for number in range(FILE_COUNT - 2):
        body = f"package wide\n\nconst filler{number:03d} = {number}\n"
        if number < USES:
            body += f"func direct{number:03d}() int {{ return Receiver00{{}}.Probe(1) }}\n"
        path = write(wide / f"f{number:03d}.go", body)
        if number < USES:
            uses.append(site(path, "Receiver00{}.[[Probe]](1)"))
    write(wide / "zz_hot.go", "package wide\n\n/*" + " " * HOT_BYTES + "*/\ntype Hot = int\n")
    methods = ["package wide\n"]
    for number in range(RECEIVERS + 2):
        receiver = f"Receiver{number:02d}"
        methods.append(f"type {receiver} struct{{}}")
        methods.append(f"func ({receiver}) Probe(value Hot) Hot {{ return value }}")
        if number < RECEIVERS:
            methods.append(f"func ({receiver}) Seal() int {{ return {number} }}")
    receivers = write(wide / "zz_methods.go", "\n".join(methods) + "\n")
    caller = write(root / "caller/caller.go", """package caller

import "example.test/large-navigation/wide"

func Call() int { return wide.Receiver00{}.Probe(2) }
""")
    uses.append(site(caller, "Receiver00{}.[[Probe]](2)"))
    implementations = [site(receivers, f"(Receiver{number:02d}) [[Probe]](") for number in range(RECEIVERS)]
    return site(api, "[[Probe]](int) int"), site(api, "type [[Contract]] interface"), implementations, uses


def params(target, delta=0):
    position = target.selection()["start"]
    position["character"] += delta
    return {"textDocument": {"uri": target.path.as_uri()}, "position": position}


def check_locations(response, expected):
    if isinstance(response, dict) and "error" in response:
        raise RuntimeError(f"navigation failed: {response['error']}")
    locations = response["result"]
    ranges = [(str(path_from_uri(row["uri"])), row["range"]) for row in locations or []]
    actual = sorted(json.dumps(item, sort_keys=True) for item in ranges)
    wanted = sorted(json.dumps((str(target.path), target.selection()), sort_keys=True) for target in expected)
    if actual != wanted:
        raise RuntimeError(f"expected {wanted}, got {actual}")


def log_rows(path):
    if not path.is_file():
        return []
    lines = path.read_bytes().splitlines(keepends=True)
    return [json.loads(line) for line in lines if line.endswith(b"\n") and line.strip()]


def await_test_postings(client, log, anchor, timeout):
    selector = site(anchor.path, "value.[[Probe]](1)", anchor.text)
    client.request("textDocument/definition", **params(selector))
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        for row in reversed(log_rows(log)):
            if row.get("event") == "postings_build" and row.get("include_tests") is True:
                return row
        if client.process.poll() is not None:
            raise RuntimeError("server stopped before postings were ready")
        time.sleep(0.025)
    raise RuntimeError("test-view postings did not become ready")


def last_matching(rows, event, request_ids):
    return [row for row in rows if row["event"] == event and row.get("req_id") in request_ids]


def collect(rows, stderr, ids):
    done = {row["req_id"]: row for row in last_matching(rows, "rpc_done", set(ids.values()))}
    if len(done) != len(ids):
        raise RuntimeError(f"missing rpc_done telemetry for {set(ids.values()) - done.keys()}")
    traces = {
        row["req_id"]: row for row in rows
        if row["event"] in {"implementation_trace", "references_trace", "implementation_query_stats"}
        and "req_id" in row
    }
    postings = last_matching(rows, "postings_consumed", {ids["duplicate-a"], ids["duplicate-b"]})
    stages = [json.loads(line.split(" ", 1)[1]) for line in stderr.splitlines() if line.startswith("rs-gopls-wp2 ")]
    rejected = [
        rejection for row in rows if row["event"] == "cache_summary" and row.get("phase") == "shutdown"
        for rejection in row.get("session_rejections", []) if rejection.get("cache") == "large_declarations"
    ]
    return {
        "rpc": {name: done[id_] for name, id_ in ids.items()},
        "traces": {name: traces[id_] for name, id_ in ids.items() if id_ in traces},
        "duplicate_matching_rounds": len(postings),
        "duplicate_postings_consumed": postings,
        "implementation_stages": stages,
        "oversized_session_rejections": sum(item["count"] for item in rejected),
        "largest_rejections": rejected,
    }


def run_session(args, root, log, targets):
    origin, hover, implementations, uses = targets
    environment = {
        **os.environ, **WORKSPACE_ENVIRONMENT,
        "RS_GOPLS_LOG_FILE": str(log), "RS_GOPLS_LOG_REDACT": "1", "RS_GOPLS_LOG_VERBOSE": "0",
        "RS_GOPLS_IMPLEMENTATION_STATS": "1", "RS_GOPLS_STUB_CACHE": "0",
    }
    ids = {"implementation": 1000, "references": 1001, "duplicate-a": 1002, "duplicate-b": 1003, "hover": 1004}
    repeats = {f"{REPEAT_REFERENCE_PREFIX}{index}": 1100 + index for index in range(args.repeat_references)}
    ids.update(repeats)
    client = LspClient([args.server], root, args.timeout, environment=environment)
    try:
        client.initialize()
        ready = await_test_postings(client, log, hover, args.timeout)
        client.send(id=ids["implementation"], method=IMPLEMENTATION, params=params(origin))
        check_locations(client.wait_response(ids["implementation"]), implementations)
        client.send(
            id=ids["references"], method=REFERENCES,
            params={**params(implementations[0]), "context": {"includeDeclaration": True}},
        )
        check_locations(client.wait_response(ids["references"]), [implementations[0], *uses])
        client.send_batch(*(
            {"id": ids[name], "method": IMPLEMENTATION, "params": params(origin, delta=1)}
            for name in ("duplicate-a", "duplicate-b")
        ))
        time.sleep(args.hover_delay_ms / 1000)
        client.send(id=ids["hover"], method=HOVER, params=params(hover))
        hover_response = client.wait_response(ids["hover"])
        if not hover_response.get("result"):
            raise RuntimeError(f"expected a hover result, got {hover_response!r}")
        for name in ("duplicate-a", "duplicate-b"):
            check_locations(client.wait_response(ids[name]), implementations)
        # Keep the original five measured requests in exactly the same order.
        for repeating in repeats.values():
            client.send(
                id=repeating, method=REFERENCES,
                params={**params(implementations[0]), "context": {"includeDeclaration": True}},
            )
            check_locations(client.wait_response(repeating), [implementations[0], *uses])
        client.shutdown()
        client.stderr.seek(0)
        stderr = client.stderr.read().decode("utf-8", errors="replace")
        return {"postings_ready": ready, **collect(log_rows(log), stderr, ids)}
    except (OSError, RuntimeError, ValueError) as error:
        raise RuntimeError(f"{error}\n{client.stderr_tail()}") from error
    finally:
        client.close()


def timing(values):
    ordered = sorted(values)
    return {
        "samples": len(ordered), "p50_ms": statistics.median(ordered),
        "p95_ms": ordered[math.ceil(0.95 * len(ordered)) - 1],
    }


def counters(sessions, lane, field):
    values = [session["traces"].get(lane, {}).get(field, session["rpc"][lane].get(field)) for session in sessions]
    # The baseline binary predates some instrumentation. Missing is distinct from zero.
    return values if any(value is not None for value in values) else None


def summary(sessions):
    implementation = [session["rpc"]["implementation"] for session in sessions]
    references = [session["rpc"]["references"] for session in sessions]
    summary = {
        "implementation": timing(row["total_ms"] for row in implementation),
        "references": timing(row["total_ms"] for row in references),
        "hover_dispatch_wait": timing(session["rpc"]["hover"]["dispatch_queue_ms"] for session in sessions),
        "hover_finished_while_implementation_pending": [
            session["rpc"]["hover"]["ts_ms"] < max(session["rpc"][key]["ts_ms"] for key in ("duplicate-a", "duplicate-b"))
            for session in sessions
        ],
        "implementation_declaration_hits": [
            row.get("shared_disk", {}).get("artifacts", {}).get("declarations", {}).get("cache_hits", 0)
            for row in implementation
        ],
        "reference_declaration_hits": counters(sessions, "references", "declaration_cache_hits"),
        "implementation_package_linear_fallbacks": counters(sessions, "implementation", "package_linear_fallbacks"),
        "implementation_indexed_package_lookups": counters(sessions, "implementation", "indexed_package_lookups"),
        "implementation_declaration_metadata_validations": counters(sessions, "implementation", "declaration_metadata_validations"),
        "reference_fingerprint_recomputes": counters(sessions, "references", "reference_fingerprint_recomputes"),
        "reference_package_lookup_hits": counters(sessions, "references", "reference_package_lookup_hits"),
        "reference_package_file_visits": counters(sessions, "references", "reference_package_file_visits"),
        "implementation_large_declaration_productions": counters(sessions, "implementation", "large_declaration_productions"),
        "oversized_session_rejections": [session["oversized_session_rejections"] for session in sessions],
        "duplicate_matching_rounds": [session["duplicate_matching_rounds"] for session in sessions],
    }
    repeated = [row["total_ms"] for session in sessions for name, row in session["rpc"].items()
                if name.startswith(REPEAT_REFERENCE_PREFIX)]
    if repeated:
        summary["repeated_references"] = timing(repeated)
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=executable)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--sessions", type=int, default=5)
    parser.add_argument("--timeout", type=float, default=120)
    parser.add_argument("--hover-delay-ms", type=float, default=20)
    parser.add_argument("--repeat-references", type=int, default=0,
                        help="additional same-coordinate references after the original timed requests")
    parser.add_argument(
        "--expect-interface-contract-references", action="store_true",
        help="also expect the fixture's call through the matching interface",
    )
    args = parser.parse_args()
    if args.sessions < 1 or not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("positive sessions and a finite positive timeout are required")
    if not math.isfinite(args.hover_delay_ms) or args.hover_delay_ms < 0:
        parser.error("hover delay must be finite and nonnegative")
    if args.repeat_references < 0:
        parser.error("repeat references count must be nonnegative")
    with tempfile.TemporaryDirectory(prefix="rs-gopls-large-nav-") as directory:
        sandbox = Path(directory).resolve()
        root = sandbox / "workspace"
        targets = fixture(root)
        origin, _, _, uses = targets
        if args.expect_interface_contract_references:
            uses.append(site(origin.path, "value.[[Probe]](1)", origin.text))
        go_version = subprocess.check_output(["go", "version"], text=True, cwd=root, timeout=args.timeout).strip()
        runs = []
        for number in range(args.sessions):
            runs.append(run_session(args, root, sandbox / f"session-{number}.jsonl", targets))
            measurement = runs[-1]["rpc"]
            print(
                f"session {number + 1}/{args.sessions} implementation {measurement['implementation']['total_ms']:.3f} ms, "
                f"references {measurement['references']['total_ms']:.3f} ms", flush=True,
            )
    report = {
        "server": args.server, "server_sha256": hashlib.sha256(Path(args.server).read_bytes()).hexdigest(),
        "go_version": go_version, "package_files": FILE_COUNT, "hot_padding_bytes": HOT_BYTES,
        "expected_implementation_count": RECEIVERS, "expected_reference_count": len(uses) + 1,
        "reference_expectation": "interface-contracts" if args.expect_interface_contract_references else "direct",
        "negative_local_type_name": "int", "percentiles": "median and nearest-rank P95",
        "telemetry": "default JSONL plus RS_GOPLS_IMPLEMENTATION_STATS=1 stderr, persistent stubs disabled",
        "hover_delay_ms": args.hover_delay_ms, "summary": summary(runs), "sessions": runs,
        "repeat_references_per_session": args.repeat_references,
    }
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(report["summary"], indent=2))


if __name__ == "__main__":
    main()
