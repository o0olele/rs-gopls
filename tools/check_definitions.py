#!/usr/bin/env python3
"""Run exact Go definition checks against a native LSP executable."""

import argparse
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from lsp_harness import LspClient, Site, executable, path_from_uri, position_at


MARKER = re.compile(r"\[\[([a-zA-Z0-9_-]+):([^\]\r\n]+)\]\]")
FIXTURE = {
    "go.mod": "module example.test/definition\n\ngo 1.22\n",
    "main.go": """package main

import helper [[import:"example.test/definition/service"]]
import [[default-import:"fmt"]]

type API struct {
    [[service-field:Service]] *helper.Service
}

func (api *API) [[initialize:initialize]]() {}

func check([[parameter:argument]] string) {
    outer := [[parameter-use:argument]]
    {
        [[shadow-declaration:outer]] := "shadow"
        /* 🙂 */ _ = [[shadow-use:outer]]
    }
    _ = outer
    [[private-use:registerRoutes]]()
    var _ *[[private-type-use:context]]
    helper.[[imported-function:Create]]()
    [[default-import-use:fmt]].Println()

    api := &API{}
    api.[[method-use:initialize]]()
    _ = api.[[field-use:Service]]
    api.Service.[[field-method:Run]]()
    wrapper := &helper.Service{}
    wrapper.[[short-method:Run]]()
    var explicit *helper.Service
    explicit.[[explicit-method:Run]]()

    helper.Create().Next().[[chained-method:Run]]()
    created, _ := helper.Pair()
    created.[[tuple-method:Run]]()
    var embedded helper.Embedded
    embedded.[[embedded-method:Run]]()
    var interfaceTyped helper.Runner
    interfaceTyped.[[interface-method:Run]]()
    var alias helper.Alias
    alias.[[alias-method:Run]]()
    generic := helper.Box[string]{}
    _ = generic.[[generic-field:Value]]
    typed := helper.Box[*helper.Service]{}
    typed.Value.[[generic-field-method:Run]]()
    _ = (*helper.Service).[[pointer-method-expression:Run]]
}

func main() {}

var [[package-shadow:float32]] = 1
var _ = [[package-shadow-use:float32]]
var _ [[builtin-int:int]]
var _ = [[builtin-len:len]]([]int{})
var _ = [[builtin-true:true]]
var _ = [[builtin-false:false]]
var _ *int = [[builtin-nil:nil]]
const _ = [[builtin-iota:iota]]

func checkShadow() {
    [[local-shadow:len]] := 1
    _ = [[local-shadow-use:len]]
    [[literal-shadow:true]] := 1
    _ = [[literal-shadow-use:true]]
}
""",
    "callables.go": """package main

type FirstResult struct { [[first-result-field:First]] string }
type SecondResult struct { [[second-result-field:Second]] string }
type Callback func() FirstResult
type AliasCallback = Callback
type CallbackReceiver struct{}

func (CallbackReceiver) Build() FirstResult { return FirstResult{} }
func (*CallbackReceiver) BuildPointer() FirstResult { return FirstResult{} }
func makeFactory() func() FirstResult { return func() FirstResult { return FirstResult{} } }

func callables(r CallbackReceiver, callback Callback, alias AliasCallback) {
    [[callback-binding:local]] := func() (FirstResult, SecondResult) { return FirstResult{}, SecondResult{} }
    first, second := [[callback-binding-use:local]]()
    _ = first.[[local-callback-first:First]]
    _ = second.[[local-callback-second:Second]]
    _ = callback().[[typed-callback:First]]
    _ = alias().[[alias-callback:First]]
    type LocalCallback func() FirstResult
    var typedLocal LocalCallback
    _ = typedLocal().[[local-type-callback:First]]
    var anonymous struct{ Run func() FirstResult }
    _ = anonymous.Run().[[callback-field:First]]

    bound := r.Build
    _ = bound().[[method-value-result:First]]
    call := CallbackReceiver.Build
    _ = call(r).[[method-expression-result:First]]
    boundPointer := r.BuildPointer
    _ = boundPointer().[[pointer-method-value-result:First]]
    callPointer := (*CallbackReceiver).BuildPointer
    _ = callPointer(&r).[[pointer-method-expression-result:First]]

    _ = makeFactory()().[[higher-order-result:First]]
    _ = (func() FirstResult { return FirstResult{} })().[[literal-call-result:First]]
    _ = firstFromFactory.[[cross-file-var-first:Text]]
    _ = secondFromFactory.[[cross-file-var-second:Message]]
    _ = packageClosure().[[cross-file-closure:Text]]
    _ = packageFactory()().[[cross-file-higher-order:Text]]
    _ = packageInlineCallback().[[cross-file-inline-callback:Count]]

    {
        type FirstResult struct { Other int }
        specific := func() FirstResult { return FirstResult{} }
        _ = specific().[[shadowed-result-type:First]]
    }

    { local := 7; _ = local().[[non-function-shadow:First]] }
    _ = (&callback)().[[pointer-callback-no-call:First]]
    _ = cycleA().[[initializer-cycle:First]]
}
""",
    "callable_vars.go": """package main

import provider "example.test/definition/service"

var firstFromFactory, secondFromFactory = provider.NewRecords()
var packageClosure = func() provider.Record { return provider.Record{} }
var packageFactory = func() func() provider.Record { return packageClosure }
var packageInlineCallback = func() struct { [[inline-callback-field:Count]] int } { panic("unused") }

var cycleA = cycleB
var cycleB = cycleA
""",
    "containers.go": """package main
import helper "example.test/definition/service"

type Item struct {
    [[container-field:Label]] string
    [[container-view:View]] struct{ [[nested-inline-field:Title]] string }
}
func (*Item) [[container-pointer-method:Set]]() {}
type NamedItems []Item
type NamedArray [1]Item
type NamedMap map[string]Item
type DefinedItem Item
type DefinedRunner helper.Runner
type EmbeddedItem struct { Item }
type DefinedEmbeddedItem EmbeddedItem
type NamedChan <-chan Item
type mapKey string
const [[literal-map-key-const:entry]] mapKey = "entry"

func getItems() NamedItems { return nil }
func containers(sendOnly chan <-Item, ch NamedChan, values NamedMap, array *NamedArray) {
    _ = getItems()[0].[[slice-index-field:Label]]
    _ = array[0].[[pointer-array-field:Label]]
    _ = values["entry"].[[map-index-field:Label]]
    found, _ := values["entry"]
    _ = found.[[map-assignment:Label]]
    for _, item := range getItems() {
        _ = item.[[range-slice-field:Label]]
    }
    for _, item := range values {
        _ = item.[[range-map-field:Label]]
    }
    mapKeys := map[Item]int{}
    for item := range mapKeys {
        _ = item.[[range-map-key:Label]]
    }
    for item := range ch {
        _ = item.[[range-channel:Label]]
    }
    select {
    case item, _ := <-ch:
        _ = item.[[select-channel:Label]]
        item.[[select-pointer-method:Set]]()
    default:
    }
    fromChannel := <-ch
    _ = fromChannel.[[receive-channel:Label]]
    _ = (<-sendOnly).[[send-only-none:Label]]
    getItems()[0].[[slice-addressable:Set]]()
    values["entry"].[[map-not-addressable:Set]]()
    found.[[map-copy-addressable:Set]]()
    var pointerValues map[string]*Item
    pointerValues["entry"].[[map-pointer-value:Set]]()
    ([1]Item{})[0].[[array-not-addressable:Set]]()
    array[0].[[pointer-array-addressable:Set]]()

    var nested struct{ [[inline-field:Inner]] Item }
    _ = nested.[[anonymous-selector:Inner]]
    _ = nested.Inner.[[anonymous-chain:Label]]
    _ = found.[[anonymous-field-chain:View]].[[anonymous-nested:Title]]
    _ = helper.Inline().[[cross-file-inline:Entry]]
    _ = helper.Inline().Entry.[[cross-file-inline-chain:Text]]
    {
        _ = (struct{ /* 🙂 */ [[inline-shadow-left:Same]] int }{}).[[inline-shadow-left-use:Same]]
    }
    {
        _ = (struct{ [[inline-shadow-right:Same]] string }{}).[[inline-shadow-right-use:Same]]
    }

    _ = DefinedItem{}.[[defined-field:Label]]
    DefinedItem{}.[[defined-method-absent:Set]]()
    _ = DefinedEmbeddedItem{}.[[defined-promoted-field:Label]]
    var runner DefinedRunner
    runner.[[defined-interface-method:Run]]()
    var inlineRunner interface{ [[inline-interface-decl:Run]]() Item }
    _ = inlineRunner.[[inline-interface-method:Run]]().[[inline-interface-result:Label]]

    _ = []Item{{[[elided-struct-field:Label]]: "one"}}
    _ = map[mapKey]Item{[[literal-map-key-use:entry]]: {[[elided-map-field:Label]]: "two"}}
    _ = map[Item]int{{[[elided-map-key-field:Label]]: "three"}: 3}
}
""",
    "generics.go": """package main
import gen "example.test/definition/generics"

type GenericItem struct{ [[generic-item-label:Label]] string }
type GenericOther struct{ Label string }
type GenericItems []GenericItem
type GenericMap map[string]GenericItem

func Identity[T any](value T) T { return value }
func Identical[T any](left, right T) T { return left }
func Head[S ~[]E, E any](data S) E { return data[0] }
func Entry[M ~map[K]V, K comparable, V any](data M, key K) V { return data[key] }
func Fixed[T any](data [2]T) T { return data[0] }

type GenericCount int
func (GenericCount) [[count-method-decl:Counted]]() {}
func Numeric[T ~int](left, right T) T { return left }

type LocalRunner interface{ [[local-constraint-decl:Run]]() GenericItem }
func Required[T LocalRunner](value T) T { return value }
type ValidRunner struct{ [[valid-method-constraint-field:Label]] string }
func (ValidRunner) Run() GenericItem { return GenericItem{} }
type PointerRunner struct{ [[pointer-method-constraint-field:Label]] string }
func (*PointerRunner) Run() GenericItem { return GenericItem{} }

type ReceiverVar int
type GenericHolder[T LocalRunner] struct{ Inner T }
func (h GenericHolder[[[receiver-parameter-decl:ReceiverVar]]]) Constraint(value [[receiver-parameter-use:ReceiverVar]]) GenericItem {
    var local [[receiver-parameter-body:ReceiverVar]]
    _ = local
    return value.[[receiver-method:Run]]()
}

func G[T LocalRunner, U interface{ [[inline-constraint-decl:Build]]() GenericItem }](r T, b U) {
    _ = r.[[local-constraint-call:Run]]().[[constraint-call-result:Label]]
    _ = b.[[inline-constraint-call:Build]]()
}
func ImportedConstraint[T gen.Runner](value T) {
    _ = value.[[imported-constraint-call:Run]]().[[imported-constraint-result:Label]]
}

func generics(data GenericItems, table GenericMap, handlers []func(GenericItem) GenericItem, i int) {
    _ = Identity(GenericItem{}).[[implicit-generic-field:Label]]
    _ = Identity[GenericItem](GenericItem{}).[[explicit-generic-field:Label]]
    _ = Identity[*GenericItem](&GenericItem{}).[[explicit-pointer-field:Label]]
    _ = gen.Identity[gen.Record](gen.Record{}).[[qualified-explicit-field:Label]]
    _ = gen.Identity(gen.Record{}).[[qualified-implicit-field:Label]]
    _ = gen.Second[string]("x", GenericItem{}).[[partial-generic-field:Label]]
    _ = gen.Second[string, GenericItem]("x", GenericItem{}).[[full-generic-field:Label]]
    _, item := gen.Pair[int](4, GenericItem{})
    _ = item.[[partial-tuple-field:Label]]
    _ = Head(data).[[slice-constraint-field:Label]]
    _ = Entry(table, "x").[[map-constraint-field:Label]]
    _ = Fixed([2]GenericItem{}).[[array-inference-field:Label]]
    _ = Fixed([3]GenericItem{}).[[array-conflict-missing:Label]]
    _ = Identical(GenericItem{}, GenericOther{}).[[conflict-generic-missing:Label]]
    _ = Identity[GenericItem]().[[missing-argument-no-result:Label]]
    _ = gen.Box[GenericItem](gen.Box[GenericItem]{}).Value.[[generic-convert-field:Label]]
    _ = handlers[i](GenericItem{}).[[indexed-call-generic-syntax:Label]]
    callback := gen.Identity[gen.Record]
    _ = callback(gen.Record{}).[[explicit-callback-field:Label]]
    Numeric(1, GenericCount(2)).[[typed-number-wins:Counted]]()
    _ = Required(ValidRunner{}).[[valid-method-constraint:Label]]
    _ = Required(&PointerRunner{}).[[accept-pointer-constraint:Label]]
    _ = Required(PointerRunner{}).[[reject-value-constraint:Label]]
    _ = Required(GenericItem{}).[[reject-missing-method:Label]]
}
""",
    "generics/generics.go": """package generics

type Record struct{ [[external-generic-label:Label]] string }
type Runner interface{ [[imported-constraint-decl:Run]]() Record }
type Box[T any] struct{ Value T }
func Identity[T any](value T) T { return value }
func Second[A, B any](a A, b B) B { return b }
func Pair[A, B any](a A, b B) (A,B) { return a,b }
""",
    "helpers.go": """package main

type [[private-type:context]] struct{}
func [[private-function:registerRoutes]]() {}
""",
    "service/service.go": """package service

type [[service-type:Service]] struct{}
type Alias = Service
type Embedded struct{ *Service }
type Runner interface{ [[interface-declaration:Run]]() }
type Box[T any] struct{ [[generic-declaration:Value]] T }

func (s *Service) [[run:Run]]() {}
func (s *Service) Next() *Service { return s }
func [[create:Create]]() *Service { return &Service{} }
func Pair() (*Service, error) { return Create(), nil }

type Record struct{ [[cross-file-inline-final:Text]] string }
type Message struct{ [[cross-file-second-result:Message]] string }
func NewRecords() (Record, Message) { return Record{}, Message{} }
func Inline() struct{ [[cross-file-inline-field:Entry]] Record } { panic("placeholder") }
""",
    "dotuse/dotuse.go": """package dotuse
import . "example.test/definition/service"
var _ = [[dot-function:Create]]()
var _ *[[dot-type:Service]]
""",
    "collision/collision.go": """package collision
func Create() {}
""",
    "ambiguous/ambiguous.go": """package ambiguous
import (
    . "example.test/definition/service"
    . "example.test/definition/collision"
)
var _ = [[dot-ambiguous:Create]]
""",
}
FIXTURE_CASES = (
    (1, "parameter-use", "parameter"),
    (1, "shadow-use", "shadow-declaration"),
    (1, "private-use", "private-function"),
    (1, "private-type-use", "private-type"),
    (1, "import", "import"),
    (1, "imported-function", "create"),
    (1, "default-import-use", "default-import"),
    (2, "method-use", "initialize"),
    (2, "field-use", "service-field"),
    (2, "field-method", "run"),
    (2, "short-method", "run"),
    (2, "explicit-method", "run"),
    (3, "chained-method", "run"),
    (3, "tuple-method", "run"),
    (3, "embedded-method", "run"),
    (3, "interface-method", "interface-declaration"),
    (3, "alias-method", "run"),
    (3, "generic-field", "generic-declaration"),
    (3, "generic-field-method", "run"),
    (3, "pointer-method-expression", "run"),
    (3, "local-shadow-use", "local-shadow"),
    (3, "literal-shadow-use", "literal-shadow"),
    (3, "package-shadow-use", "package-shadow"),
    (3, "dot-function", "create"),
    (3, "dot-type", "service-type"),
    (3, "dot-ambiguous", None),
    (4, "slice-index-field", "container-field"),
    (4, "pointer-array-field", "container-field"),
    (4, "map-index-field", "container-field"),
    (4, "map-assignment", "container-field"),
    (4, "range-slice-field", "container-field"),
    (4, "range-map-field", "container-field"),
    (4, "range-map-key", "container-field"),
    (4, "range-channel", "container-field"),
    (4, "select-channel", "container-field"),
    (4, "select-pointer-method", "container-pointer-method"),
    (4, "receive-channel", "container-field"),
    (4, "send-only-none", None),
    (4, "slice-addressable", "container-pointer-method"),
    (4, "map-not-addressable", None),
    (4, "map-copy-addressable", "container-pointer-method"),
    (4, "map-pointer-value", "container-pointer-method"),
    (4, "array-not-addressable", None),
    (4, "pointer-array-addressable", "container-pointer-method"),
    (4, "anonymous-selector", "inline-field"),
    (4, "anonymous-chain", "container-field"),
    (4, "anonymous-field-chain", "container-view"),
    (4, "anonymous-nested", "nested-inline-field"),
    (4, "cross-file-inline", "cross-file-inline-field"),
    (4, "cross-file-inline-chain", "cross-file-inline-final"),
    (4, "inline-shadow-left-use", "inline-shadow-left"),
    (4, "inline-shadow-right-use", "inline-shadow-right"),
    (4, "defined-field", "container-field"),
    (4, "defined-method-absent", None),
    (4, "defined-promoted-field", "container-field"),
    (4, "defined-interface-method", "interface-declaration"),
    (4, "inline-interface-method", "inline-interface-decl"),
    (4, "inline-interface-result", "container-field"),
    (4, "elided-struct-field", "container-field"),
    (4, "literal-map-key-use", "literal-map-key-const"),
    (4, "elided-map-field", "container-field"),
    (4, "elided-map-key-field", "container-field"),
    (5, "callback-binding-use", "callback-binding"),
    (5, "local-callback-first", "first-result-field"),
    (5, "local-callback-second", "second-result-field"),
    (5, "typed-callback", "first-result-field"),
    (5, "alias-callback", "first-result-field"),
    (5, "local-type-callback", "first-result-field"),
    (5, "callback-field", "first-result-field"),
    (5, "method-value-result", "first-result-field"),
    (5, "method-expression-result", "first-result-field"),
    (5, "pointer-method-value-result", "first-result-field"),
    (5, "pointer-method-expression-result", "first-result-field"),
    (5, "higher-order-result", "first-result-field"),
    (5, "literal-call-result", "first-result-field"),
    (5, "cross-file-var-first", "cross-file-inline-final"),
    (5, "cross-file-var-second", "cross-file-second-result"),
    (5, "cross-file-closure", "cross-file-inline-final"),
    (5, "cross-file-higher-order", "cross-file-inline-final"),
    (5, "cross-file-inline-callback", "inline-callback-field"),
    (5, "shadowed-result-type", None),
    (5, "non-function-shadow", None),
    (5, "pointer-callback-no-call", None),
    (5, "initializer-cycle", None),
    (6, "implicit-generic-field", "generic-item-label"),
    (6, "explicit-generic-field", "generic-item-label"),
    (6, "explicit-pointer-field", "generic-item-label"),
    (6, "qualified-explicit-field", "external-generic-label"),
    (6, "qualified-implicit-field", "external-generic-label"),
    (6, "partial-generic-field", "generic-item-label"),
    (6, "full-generic-field", "generic-item-label"),
    (6, "partial-tuple-field", "generic-item-label"),
    (6, "slice-constraint-field", "generic-item-label"),
    (6, "map-constraint-field", "generic-item-label"),
    (6, "array-inference-field", "generic-item-label"),
    (6, "array-conflict-missing", None),
    (6, "conflict-generic-missing", None),
    (6, "missing-argument-no-result", None),
    (6, "generic-convert-field", "generic-item-label"),
    (6, "indexed-call-generic-syntax", "generic-item-label"),
    (6, "explicit-callback-field", "external-generic-label"),
    (6, "local-constraint-call", "local-constraint-decl"),
    (6, "constraint-call-result", "generic-item-label"),
    (6, "inline-constraint-call", "inline-constraint-decl"),
    (6, "imported-constraint-call", "imported-constraint-decl"),
    (6, "imported-constraint-result", "external-generic-label"),
    (6, "receiver-parameter-use", "receiver-parameter-decl"),
    (6, "receiver-parameter-body", "receiver-parameter-decl"),
    (6, "receiver-method", "local-constraint-decl"),
    (6, "typed-number-wins", "count-method-decl"),
    (6, "valid-method-constraint", "valid-method-constraint-field"),
    (6, "accept-pointer-constraint", "pointer-method-constraint-field"),
    (6, "reject-value-constraint", None),
    (6, "reject-missing-method", None),
)
BUILTIN_CASES = (
    ("builtin-int", "type [[int]] int"),
    ("builtin-len", "func [[len]]("),
    ("builtin-true", "[[true]] = 0 == 0"),
    ("builtin-false", "[[false]] = 0 != 0"),
    ("builtin-nil", "var [[nil]] Type"),
    ("builtin-iota", "const [[iota]] = 0"),
)


def write_fixture(root):
    sites = {}
    for relative, source in FIXTURE.items():
        path = root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        spans = {}

        parts = []
        previous = 0
        offset = 0
        for match in MARKER.finditer(source):
            preceding = source[previous:match.start()]
            label, token = match.groups()
            offset += len(preceding)
            spans[label] = (offset, offset + len(token))
            offset += len(token)
            parts.extend([preceding, token])
            previous = match.end()
        parts.append(source[previous:])
        text = "".join(parts)
        path.write_text(text, encoding="utf-8", newline="\n")
        for label, (start, end) in spans.items():
            sites[label] = Site(path, text, start, end)
    return sites


def check_location(client, source, target):
    response = client.request(
        "textDocument/definition",
        textDocument={"uri": source.path.as_uri()},
        position=source.cursor(),
    )
    locations = response if isinstance(response, list) else [response] if response else []
    if target is None:
        if not locations:
            return
        raise RuntimeError(f"expected no unambiguous definition, received {response!r}")
    if len(locations) == 1:
        result = locations[0]
        uri = result.get("targetUri", result.get("uri"))
        selection = result.get("targetSelectionRange", result.get("range"))
        expected = target.selection()
        if (
            uri and path_from_uri(uri) == target.path and selection
            and selection == expected
        ):
            return
    raise RuntimeError(f"expected {target.path} at {target.selection()}, received {response!r}")


def exercise(command, root, cases, timeout, overlays=()):
    client = LspClient([command], root, timeout)
    failures = []
    try:
        client.initialize()
        for path, text in {source.path: source.text for _, source, _ in cases}.items():
            client.open_document(path, text)

        def check(label, source, target):
            try:
                check_location(client, source, target)
            except RuntimeError as exc:
                failures.append(f"{label}: {exc}")

        for label, source, target in cases:
            check(label, source, target)

        for source, target in overlays:
            prefix = "// unsaved buffer line\n"
            if all(origin.path != target.path for _, origin, _ in cases):
                client.open_document(target.path, target.text)
            client.change_document(target.path, 2, prefix + target.text)
            moved = Site(target.path, prefix + target.text, target.start + len(prefix), target.end + len(prefix))
            check("unsaved target", source, moved)
            client.close_document(target.path)
            check("restored disk target", source, target)

        client.shutdown()
    finally:
        client.close()

    count = len(cases) + 2 * len(overlays)
    for failure in failures:
        print(f"FAIL {failure}", file=sys.stderr)
    print(f"{root}: {count - len(failures)}/{count} definitions matched")
    return not failures


def locate(path, template):
    text = path.read_text(encoding="utf-8")
    before, token, after = re.fullmatch(r"(.+?|)\[\[(.+?)\]\](.*)", template).groups()
    parts = [r"\s+".join(re.escape(word) for word in re.split(r"\s+", piece)) for piece in (before, after)]
    match = re.search(parts[0] + f"({re.escape(token)})" + parts[1], text)
    if not match:
        raise RuntimeError(f"could not find {template!r} in {path}")
    return Site(path, text, *match.span(1))


def builtin_cases(root, sites):
    goroot = subprocess.check_output(
        ["go", "env", "GOROOT"], cwd=root, encoding="utf-8",
        env={**os.environ, "GOWORK": "off", "GOPROXY": "off"},
    ).strip()
    builtin = (Path(goroot) / "src" / "builtin" / "builtin.go").resolve()
    return [(source, sites[source], locate(builtin, target)) for source, target in BUILTIN_CASES]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=executable)
    parser.add_argument("--stage", type=int, choices=(1, 2, 3, 4, 5, 6), default=1)
    parser.add_argument("--timeout", type=float, default=60.0)
    args = parser.parse_args()
    if not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("--timeout must be positive and finite")

    try:
        with tempfile.TemporaryDirectory(prefix="rs-gopls-definition-check-") as directory:
            root = Path(directory).resolve()
            sites = write_fixture(root)
            cases = [
                (source, sites[source], sites[target] if target else None)
                for stage, source, target in FIXTURE_CASES
                if stage <= args.stage
            ]
            if args.stage >= 3:
                cases.extend(builtin_cases(root, sites))
            overlays = [(sites["private-use"], sites["private-function"])]
            if args.stage >= 5:
                overlays.append((sites["cross-file-closure"], sites["cross-file-inline-final"]))
            success = exercise(args.candidate, root, cases, args.timeout, overlays)
    except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
        print(f"Definition check failed: {exc}", file=sys.stderr)
        return 1
    return int(not success)


if __name__ == "__main__":
    raise SystemExit(main())
