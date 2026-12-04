"""Check local and workspace references, including cancellation."""

from lsp_harness import PausedGoList, expect_error, notify_changes, session, site, wait_for_response, write

from ._assertions import check_references, reference_params
from .hierarchy import prepare_hierarchy


def check_reference_locals(executable_path, root, timeout):
    write(root / "go.mod", "module example.test/reflocal\n\ngo 1.22\n")
    caller = write(
        root / "caller.go",
        "package reflocal\n\n"
        "func split(n int) (int, bool) { return n, true }\n"
        "func call() int {\n"
        "    value := 1\n"
        "    value, ok := split(value)\n"
        "    if !ok { return 0 }\n"
        "    {\n"
        "        value := value + 1\n"
        "        _ = value\n"
        "    }\n"
        "    /* \U0001f9ea */ return value\n"
        "}\n",
    )
    outer_decl = site(caller, "    [[value]] := 1")
    reused = site(caller, "    [[value]], ok :=")
    input_use = site(caller, "split([[value]])")
    shadow_decl = site(caller, "        [[value]] := value + 1")
    shadow_initializer = site(caller, "value := [[value]] + 1")
    shadow_use = site(caller, "        _ = [[value]]")
    outer_use = site(caller, "*/ return [[value]]")
    outer_uses = (reused, input_use, shadow_initializer, outer_use)

    with session(executable_path, root, timeout) as client:
        client.open_document(caller, outer_decl.text)
        check_references(client, reused, outer_uses)
        check_references(client, outer_use, (*outer_uses, outer_decl), include_declaration=True)
        check_references(client, shadow_initializer, outer_uses)
        check_references(client, shadow_decl, (shadow_use,))
        check_references(client, shadow_use, (shadow_decl, shadow_use), include_declaration=True)


def check_reference_workspace(executable_path, root, timeout):
    write(root / "go.mod", "module example.test/refscope\n\ngo 1.22\n")
    target = write(root / "dep" / "target.go", "package dep\n\nfunc Run() {}\n")
    sibling = write(root / "dep" / "sibling.go", "package dep\n\nfunc localUse() { Run() }\n")
    internal = write(
        root / "dep" / "internal_test.go",
        "package dep\n\nfunc internalUse() { Run() }\n",
    )
    external = write(
        root / "dep" / "external_test.go",
        'package dep_test\nimport target "example.test/refscope/dep"\n'
        "func externalUse() { target.Run() }\n",
    )
    write(
        root / "other" / "other.go",
        "package other\n\ntype Other struct{}\nfunc (Other) Run() {}\nfunc Run() {}\n",
    )
    caller = write(
        root / "consumer" / "caller.go",
        'package consumer\nimport ("example.test/refscope/other"; target "example.test/refscope/dep")\n'
        "func Run() {}\n"
        "func call() { target.Run(); other.Run(); Run(); (other.Other{}).Run() }\n",
    )
    declaration = site(target, "func [[Run]]()")
    same_package = site(sibling, "{ [[Run]]()")
    internal_use = site(internal, "{ [[Run]]()")
    external_use = site(external, "target.[[Run]]()")
    cross_package = site(caller, "target.[[Run]]()")
    other_uses = (same_package, internal_use, external_use)

    draft_path = root / "dep" / "draft_use.go"
    draft_text = "package dep\n\nfunc draftUse() { Run() }\n"
    draft = site(draft_path, "{ [[Run]]()", draft_text)
    start = {"line": 0, "character": 0}
    prefix = "// shifted by an unsaved edit\n"
    shifted = site(caller, "target.[[Run]]()", prefix + cross_package.text)

    with session(executable_path, root, timeout, watch_files=True) as client:
        client.open_document(target, declaration.text)
        check_references(client, declaration, (*other_uses, cross_package))
        check_references(
            client,
            cross_package,
            (declaration, *other_uses, cross_package),
            include_declaration=True,
        )
        # Internal-test and external-test calls identify the same source declaration.
        check_references(client, internal_use, (*other_uses, cross_package))
        check_references(client, external_use, (*other_uses, cross_package))

        client.open_document(caller, cross_package.text)
        client.change_document_range(caller, 2, start, start, prefix)
        client.open_document(draft_path, draft.text)
        check_references(client, shifted, (*other_uses, shifted, draft))

        client.close_document(draft_path)
        check_references(client, declaration, (*other_uses, shifted))
        client.close_document(caller)
        check_references(client, declaration, (*other_uses, cross_package))

        sibling.unlink()
        notify_changes(client, (sibling, 3))
        check_references(client, declaration, (internal_use, external_use, cross_package))

    if draft_path.exists():
        raise RuntimeError(f"test overlay unexpectedly wrote {draft_path}")


def check_reference_interface_contracts(executable_path, root, timeout):
    module = "example.test/refinterfaces"
    write(root / "go.mod", f"module {module}\n\ngo 1.22\n")
    api_text = (
        "package a\n\n"
        "type I interface { Run(int); Finish() }\n"
        "type Wrong interface { Run(string) }\n"
        "type Partial interface { Run(int); Missing() }\n"
        "type Private interface { Run(int); hidden() }\n"
        "func inA(i I) { /* \U0001f9ea */ i.Run(1); _ = i.Run; _ = I.Run }\n"
        "func generic[T I](t T) { t.Run(2); T.Run(t, 3) }\n"
        "func rejected(w Wrong, p Partial, s Private) { w.Run(\"\"); p.Run(4); s.Run(5); s.hidden() }\n"
    )
    api = write(root / "a" / "contract.go", api_text)
    internal = write(api.with_name("internal_test.go"), "package a\n\nfunc inInternalTest(i I) { i.Run(6) }\n")
    receiver_text = (
        "package b\n\n"
        "type T struct{}\n"
        "/* \U0001f9ea */ func (T) Run(int) {}\n"
        "func (*T) Finish() {}\n"
        "func (T) hidden() {}\n"
        "type Value struct{}\n"
        "func (Value) Run(int) {}\n"
        "func (Value) Finish() {}\n"
        "type LocalPrivate interface { hidden() }\n"
        "func direct(t T) { t.Run(7); t.hidden() }\n"
        "func sibling(v Value) { v.Run(8) }\n"
        "func local(s LocalPrivate) { s.hidden() }\n"
    )
    receiver = write(root / "b" / "receiver.go", receiver_text)
    consumer_text = f'package c\n\nimport "{module}/a"\n\nfunc inC(i a.I) {{ /* \U0001f9ea */ i.Run(9) }}\n'
    consumer = write(root / "c" / "consumer.go", consumer_text)
    external = write(
        consumer.with_name("external_test.go"),
        f'package c_test\n\nimport "{module}/a"\n\nfunc inExternalTest(i a.I) {{ i.Run(10) }}\n',
    )
    sub = write(
        root / "d" / "sub.go",
        f'package d\n\nimport "{module}/a"\n\n'
        "type Inherited interface { a.I }\n"
        "type Left interface { a.I }\n"
        "type Right interface { a.I }\n"
        "type Diamond interface { Left; Right }\n"
        "type Redeclared interface { a.I; Run(int) }\n"
        "func inD(i Inherited, d Diamond, r Redeclared) { i.Run(11); d.Run(12); r.Run(13) }\n",
    )
    downstream = write(
        root / "e" / "downstream.go",
        f'package e\n\nimport "{module}/d"\n\n'
        "func inE(i d.Inherited, r d.Redeclared) { i.Run(14); r.Run(15) }\n",
    )
    concrete = site(receiver, "(T) [[Run]](int)")
    direct = site(receiver, "t.[[Run]](7)")
    value = site(receiver, "(Value) [[Run]](int)")
    sibling = site(receiver, "v.[[Run]](8)")
    contract = site(api, "type I interface { [[Run]](int)")
    redeclared = site(sub, "a.I; [[Run]](int)")
    redeclared_uses = (site(sub, "r.[[Run]](13)"), site(downstream, "r.[[Run]](15)"))

    def contract_uses(current_api=api_text, current_consumer=consumer_text):
        return (
            site(api, "i.[[Run]](1)", current_api),
            site(api, "i.[[Run]]; _", current_api),
            site(api, "I.[[Run]] }", current_api),
            site(api, "t.[[Run]](2)", current_api),
            site(api, "T.[[Run]](t, 3)", current_api),
            site(internal, "i.[[Run]](6)"),
            site(consumer, "i.[[Run]](9)", current_consumer),
            site(external, "i.[[Run]](10)"),
            site(sub, "i.[[Run]](11)"),
            site(sub, "d.[[Run]](12)"),
            site(downstream, "i.[[Run]](14)"),
        )

    def check_expanded(client, primary, concrete_use, uses):
        expected = (concrete_use, *uses, *redeclared_uses)
        check_references(client, primary, expected)
        check_references(client, primary, (primary, *expected), include_declaration=True)

    with session(executable_path, root, timeout) as client:
        client.open_document(receiver, receiver_text)
        check_expanded(client, concrete, direct, contract_uses())
        check_expanded(client, value, sibling, contract_uses())
        check_references(
            client, direct, (concrete, direct, *contract_uses(), *redeclared_uses), include_declaration=True,
        )
        check_references(client, contract, contract_uses())
        check_references(client, contract, (contract, *contract_uses()), include_declaration=True)
        check_references(client, redeclared, (redeclared, *redeclared_uses), include_declaration=True)
        check_references(
            client, site(receiver, "(T) [[hidden]]()"),
            (site(receiver, "t.[[hidden]]()"), site(receiver, "s.[[hidden]]()")),
        )

        callers = (
            (site(api, "func [[inA]]("), (site(api, "i.[[Run]](1)"),)),
            (site(api, "func [[generic]]["), (site(api, "t.[[Run]](2)"), site(api, "T.[[Run]](t, 3)"))),
            (site(internal, "func [[inInternalTest]]("), (site(internal, "i.[[Run]](6)"),)),
            (site(receiver, "func [[direct]]("), (direct,)),
            (site(consumer, "func [[inC]]("), (site(consumer, "i.[[Run]](9)"),)),
            (site(external, "func [[inExternalTest]]("), (site(external, "i.[[Run]](10)"),)),
            (site(sub, "func [[inD]]("), (site(sub, "i.[[Run]](11)"), site(sub, "d.[[Run]](12)"), redeclared_uses[0])),
            (site(downstream, "func [[inE]]("), (site(downstream, "i.[[Run]](14)"), redeclared_uses[1])),
        )
        expected = [
            {
                "from": prepare_hierarchy(client, "Call", caller, caller),
                "fromRanges": [call.selection() for call in calls],
            }
            for caller, calls in callers
        ]
        target = prepare_hierarchy(client, "Call", concrete, concrete, name="(T).Run")
        incoming = client.request("callHierarchy/incomingCalls", item=target)

        def caller_key(row):
            return row["from"]["uri"], row["from"]["name"]

        if not isinstance(incoming, list):
            raise RuntimeError(f"expected incoming callers for (T).Run, received {incoming!r}")
        if sorted(incoming, key=caller_key) != sorted(expected, key=caller_key):
            want = [(row["from"]["name"], row["fromRanges"]) for row in expected]
            got = [(row["from"]["name"], row["fromRanges"]) for row in incoming]
            raise RuntimeError(f"incoming calls to (T).Run: expected {want!r}, got {got!r}")

        client.open_document(api, api_text)
        edited_api = "// Unsaved contract change\n" + api_text.replace("Finish() }", "Finish(); Extra() }", 1)
        client.change_document(api, 2, edited_api)
        check_references(client, concrete, (direct,))
        check_references(client, value, (value, sibling), include_declaration=True)
        edited_contract = site(api, "type I interface { [[Run]](int)", edited_api)
        check_references(client, edited_contract, contract_uses(edited_api))

        edited_receiver = "// Shift the concrete declaration and its usage\n" + receiver_text + "func (*T) Extra() {}\n"
        client.change_document(receiver, 2, edited_receiver)
        shifted_concrete = site(receiver, "(T) [[Run]](int)", edited_receiver)
        shifted_direct = site(receiver, "t.[[Run]](7)", edited_receiver)
        edited_consumer = "// Shift the downstream use\n" + consumer_text
        client.open_document(consumer, edited_consumer)
        check_expanded(client, shifted_concrete, shifted_direct, contract_uses(edited_api, edited_consumer))

        client.close_document(receiver)
        check_references(client, concrete, (direct,))
        client.close_document(api)
        check_expanded(client, concrete, direct, contract_uses(current_consumer=edited_consumer))
        client.close_document(consumer)
        check_expanded(client, concrete, direct, contract_uses())


def check_reference_cancel(executable_path, root, timeout):
    gate = PausedGoList(root / "control", timeout)
    project = root / "project"
    go_mod = write(project / "go.mod", "module example.test/refcancel\n\ngo 1.22\n")
    write(project / "dep" / "target.go", "package dep\n\nfunc Run() {}\n")
    source = (
        'package refcancel\nimport "example.test/refcancel/dep"\n'
        "func run() { dep.Run() }\n"
    )
    primary = site(write(project / "primary.go", source), "dep.[[Run]]()")
    editable = site(
        write(project / "editable.go", source.replace("func run()", "func edit()")),
        "dep.[[Run]]()",
    )
    prefix = "// shifted while metadata was pending\n"
    shifted = site(editable.path, "dep.[[Run]]()", prefix + editable.text)
    start = {"line": 0, "character": 0}

    with session(executable_path, project, timeout, watch_files=True, **gate.environment) as client:
        client.open_document(primary.path, primary.text)
        client.open_document(editable.path, editable.text)
        check_references(client, primary, (primary, editable))

        with gate.pause():
            write(go_mod, go_mod.read_text(encoding="utf-8") + "\n// refresh the package graph\n")
            notify_changes(client, (go_mod, 2))
            client.send(id="cancel-refs", method="textDocument/references", params=reference_params(primary))
            gate.wait_for_snapshot()
            client.notify("$/cancelRequest", id="cancel-refs")
            expect_error(wait_for_response(client, "cancel-refs", min(timeout, 5)), -32800)

            client.send(id="changed-refs", method="textDocument/references", params=reference_params(editable))
            client.change_document_range(editable.path, 2, start, start, prefix)
            expect_error(wait_for_response(client, "changed-refs", min(timeout, 5)), -32801)

        check_references(client, shifted, (primary, shifted))


def check_active_reference_cancel(executable_path, root, timeout):
    write(root / "go.mod", "module example.test/refbusy\n\ngo 1.22\n")
    declaration = write(root / "target.go", "package refbusy\n\nfunc Target() {}\nfunc Marker() {}\n")
    target = site(declaration, "func [[Target]]()")
    marker = site(declaration, "func [[Marker]]()")
    uses = []
    for number in range(192):
        caller = write(
            root / f"caller_{number:03d}.go",
            f"package refbusy\n\nfunc use{number}() {{ Target() }}\n",
        )
        uses.append(site(caller, "{ [[Target]]()"))

    with session(executable_path, root, timeout) as client:
        # An exact nonlocal search first ensures the test-inclusive graph is ready.
        check_references(client, marker, ())
        client.send(id="active-refs", method="textDocument/references", params=reference_params(target, False))
        client.notify("$/cancelRequest", id="active-refs")
        expect_error(wait_for_response(client, "active-refs"), -32800)

        first = uses[0]
        edited = "// unsaved shift\n" + first.text
        shifted = site(first.path, "{ [[Target]]()", edited)
        client.send(id="dirty-refs", method="textDocument/references", params=reference_params(target, False))
        client.open_document(first.path, edited)
        expect_error(wait_for_response(client, "dirty-refs"), -32801)
        check_references(client, target, (shifted, *uses[1:]))


CASES = [
    ("reference-locals", check_reference_locals, 14),
    ("reference-workspace", check_reference_workspace, 15),
    ("reference-cancel", check_reference_cancel, 16),
    ("reference-active-cancel", check_active_reference_cancel, 17),
    ("reference-interface-contracts", check_reference_interface_contracts),
]
