use super::*;

#[test]
fn offsets_and_documentation_match_unsliced_go() {
    let code = Arc::new(String::from(
        r#"package sample
import (
    fmt2 "fmt"
    . "strings"
    _ "net/http"
)
var hidden = `var Fake = "foo"
} // type False struct{}`
var PrivateLooking = "\"}" // comment
// Grouped variables.
var (
    /* 😀 */ ValueA,
    ValueB uint32 // pair
    // ValueC only.
    ValueC, ValueMore = []int{1, 2, 3}, map[int]int{1: 1}
)
// Grouped constants.
const (
    Float = 1.
    ValueD = "a" // d
    ValueE = '}'
)
// Grouped types.
type (
    ValueF = int
    // ValueG only.
    ValueG[T any] struct { Field T }
    ValueH interface { Member() }
)
// Detached.

var ValueNoDoc int
// Deprecated: replace.
//go:noinline
func ValueI[T any](
    x T,
) int {
    var Local int
    fmt2.Println("}")
    return Local
}
func (ValueG[T]) Method() {}
/* Multi
 line. */
var Étoile = 1 // fin
"#,
    ));
    let path = Path::new("example.go");
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    let full = Source::parse(&mut parser, path.to_owned(), (*code).clone(), None).unwrap();
    assert!(!full.tree.root_node().has_error());
    let locator = Locator::scan(&mut parser, &code, None).unwrap().unwrap();
    assert!(locator.entries.contains_key("ValueD"));
    for name in [
        "Fake", "False", "hidden", "Field", "Member", "Local", "Method",
    ] {
        assert!(!locator.entries.contains_key(name));
    }
    let file = ExportFile {
        locator: Arc::new(locator),
        text: code.clone(),
        keep_docs: true,
        revision: SourceRev::Missing,
    };
    for (name, spec) in &file.locator.entries {
        let export = file.get(&mut parser, path, name, None).unwrap().unwrap();
        assert_eq!(export.imports.len(), full.imports.len());
        for (light, original) in export.imports.iter().zip(full.imports.iter()) {
            assert_eq!(light.alias, original.alias);
            assert_eq!(light.path, original.path);
        }
        let range = export.symbol.range;
        assert_eq!(
            full.lines.offset(&code, range.start),
            Some(spec.name.start as usize)
        );
        assert_eq!(
            full.lines.offset(&code, range.end),
            Some(spec.name.end as usize)
        );
        let (description, doc) = describe_with_docs(&full, range, name, Kind::TEXT);
        assert_eq!(export.description.detail, description.detail, "{name}");
        assert_eq!(
            export.description.label_suffix, description.label_suffix,
            "{name}"
        );
        assert_eq!(
            export.description.deprecated, description.deprecated,
            "{name}"
        );
        assert_eq!(
            file.locator
                .documentation(&mut parser, path, &code, range)
                .unwrap(),
            Some(doc),
            "{name}"
        );
    }
    // Included ranges must not leak into the next use of the worker parser.
    assert_eq!(
        parser.parse(&**code, None).unwrap().root_node().to_sexp(),
        full.tree.root_node().to_sexp()
    );
}

#[test]
fn unreliable_boundaries_cancellation_and_inherited_constants_are_never_guessed() {
    for tail in [
        "var A = `open",
        "var A = \"open",
        "var A = /*",
        "type A struct {",
        "func (x T] M(){}",
        "const (\n A = 1\n",
        "var A int\nvar A int",
        "var A =\nvar B int",
        "func broken() { func Visible() {} }",
    ] {
        assert!(
            Locator::scan(&mut Parser::new(), &format!("package p\n{tail}"), None)
                .unwrap()
                .is_none(),
            "{tail}"
        );
    }
    let code = Arc::new("package p\nconst ( A uint32 = iota; B; C; )\n".to_string());
    assert!(Locator::scan(&mut Parser::new(), &code, Some(&AtomicBool::new(true))).is_err());
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    let locator = Locator::scan(&mut parser, &code, None).unwrap().unwrap();
    let file = ExportFile {
        locator: Arc::new(locator),
        text: code,
        keep_docs: false,
        revision: SourceRev::Missing,
    };
    for name in ["B", "C"] {
        assert!(matches!(
            file.get(&mut Parser::new(), Path::new("p.go"), name, None)
                .unwrap(),
            Err(Route::InheritedConst)
        ));
    }
}

#[test]
fn review_balanced_invalid_declarations_do_not_prove_negative_names() {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    for broken in [
        "var Broken = (1 + )",
        "var hidden = map[int]int{1: (2 + )}",
        "type Hidden struct { Field [2 + ]int }",
        "const (A = 1; B = (1 + ); C = 3;)",
        "var (One int; Two int)",
    ] {
        let text = format!("package sample\n{broken}\n// Found.\nvar Value int\n");
        assert!(
            parser.parse(&text, None).unwrap().root_node().has_error(),
            "{broken}"
        );
        assert!(
            Locator::scan(&mut parser, &text, None).unwrap().is_none(),
            "{broken}"
        );
    }
}

#[test]
fn review_group_comment_is_shared_across_batches_and_lazy_keeps_no_text() {
    let names: Vec<_> = (0..320).map(|i| format!("Value{i:03}")).collect();
    let group = format!("Deprecated: {}", "x".repeat(128 * 1024));
    let text = Arc::new(format!(
        "package sample\n// {group}\nvar (\n{} int\n)\n",
        names.join(" int\n")
    ));
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    let mut file = ExportFile {
        locator: Arc::new(Locator::scan(&mut parser, &text, None).unwrap().unwrap()),
        text,
        keep_docs: false,
        revision: SourceRev::Missing,
    };
    for eager in [true, false] {
        file.keep_docs = eager;
        let single = file
            .get(&mut parser, Path::new("group.go"), &names[0], None)
            .unwrap()
            .unwrap();
        assert_eq!(single.doc.is_some(), eager);
        assert!(single.description.deprecated);
        let exports = file
            .grouped(
                &mut parser,
                Path::new("group.go"),
                names.iter().map(String::as_str),
                None,
            )
            .unwrap();
        assert_eq!(exports.len(), names.len());
        assert!(exports.values().all(|e| e.description.deprecated));
        if eager {
            let first = exports[&names[0]].doc.as_ref().unwrap();
            assert_eq!(&**first, group);
            assert!(
                exports
                    .values()
                    .all(|e| Arc::ptr_eq(first, e.doc.as_ref().unwrap()))
            );
            assert_eq!(Arc::strong_count(first), names.len());
        } else {
            assert!(exports.values().all(|e| e.doc.is_none()));
        }
    }
}

#[test]
fn review_shared_initializer_arrays_are_charged_once_per_spec() {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    let count = 512;
    let names = (0..count)
        .map(|i| format!("Name{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "package sample\nvar {names} = {}\n",
        vec!["[]int{1}"; count].join(", ")
    );
    let locator = Locator::scan(&mut parser, &source, None).unwrap().unwrap();
    let spec = &locator.entries["Name0"];
    assert!(
        locator
            .entries
            .values()
            .all(|entry| entry.source == spec.source)
    );
    let parsed = locator
        .slice(
            &mut parser,
            Path::new("p.go"),
            &Arc::new(source),
            &[spec],
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        parsed
            .tree
            .root_node()
            .to_sexp()
            .matches("(literal_value")
            .count(),
        count
    );
    assert_eq!(locator.weight(), locator.heap_weight());
    assert!(locator.weight() < 256 * 1024);
}

#[test]
fn only_grammar_proven_members_and_literals_leave_the_scope_tree() {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    for declaration in [
        "type Record struct { ID uint32; Label string \"tag\"; *p.Embedded; A, B [7][]*Entry; Items map[string]Box[*p.T]; C <-chan int; Send chan<- T; Fn func(x T) (r U); Meta struct{ Key string }; I interface{ M() } }",
        "type View interface { Get(a T, b *p.U) (out []T, err error); p.Reader; ~int | ~string; Embedded[T] }",
        "var Table = map[string][]*p.T{\"ok\": {&p.T{X: -1, Y: flags.Mask}, nil}}",
        "var Names = [4]string{\n\"first\", /* next */ \"second\",\n}",
        "var Obj = &Box[T]{Name: entry.Meta.Name, Data: []int{1, +2, -3}}",
        "var (Obj = T{X: 'a', Y: 0, Z: !ok};)",
    ] {
        let text = Arc::new(format!("package sample\n{declaration}\n"));
        let full = parser.parse(&**text, None).unwrap();
        assert!(!full.root_node().has_error(), "{declaration}");
        let locator = Locator::scan(&mut parser, &text, None).unwrap().unwrap();
        let gap = text.rfind('}').unwrap() - text.find('{').unwrap() - 1;
        assert_eq!(locator.proof_bytes + gap, text.len(), "{declaration}");
        let spec = locator.entries.values().next().unwrap();
        let hit = locator
            .slice(&mut parser, Path::new("p.go"), &text, &[spec], None)
            .unwrap()
            .unwrap();
        assert_eq!(
            hit.tree.root_node().to_sexp(),
            full.root_node().to_sexp(),
            "{declaration}"
        );
    }
    for declaration in [
        "var Table = []int{1 + 2, f(3)}",
        "type X struct { Field [2 + 1]int }",
        "type X interface { Method(x ...int) }",
        "var Table = []string{\"a\\tb\"}",
        "type X struct { 名 string }",
    ] {
        let text = format!("package sample\n{declaration}\n");
        let locator = Locator::scan(&mut parser, &text, None).unwrap().unwrap();
        assert_eq!(locator.proof_bytes, text.len(), "{declaration}");
    }
}

#[test]
fn sharing_a_folded_header_requires_an_independently_proven_body_and_exact_tail() {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    let source = "package p\nvar A = []int{1}\nvar B = []int{2, 3}\n";
    let locator = Locator::scan(&mut parser, source, None).unwrap().unwrap();
    assert_eq!(locator.proof_bytes, "package p\nvar A = []int{}\n".len());
    let tree = locator
        .slice(
            &mut parser,
            Path::new("p.go"),
            &Arc::new(source.into()),
            &[&locator.entries["B"]],
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        tree.tree
            .root_node()
            .to_sexp()
            .matches("(int_literal")
            .count(),
        2
    );
    for broken in [
        "var C = []int{3 + }",
        "var C = []int{3} +",
        "var C = []int{4\n}",
    ] {
        let text = format!("{source}{broken}\n");
        assert!(
            Locator::scan(&mut parser, &text, None).unwrap().is_none(),
            "{broken}"
        );
    }
}

#[test]
fn balanced_errors_cannot_be_hidden_by_scope_folding() {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    for broken in [
        "type Broken struct { A int /*\n*/ B int }",
        "type Broken interface { A() /*\n*/ B() }",
        "type Broken struct { F [] }",
        "type Broken struct { F map[string] }",
        "type Broken struct { Field int Next string }",
        "type Broken interface { M(x +) }",
        "type Broken interface { ~int | }",
        "type Broken interface { F(a []int, b *) }",
        "var Broken = T{A: 1 + }",
        "var Broken = []int{1\n}",
        "var Broken = []int{1 /* line\n break */ }",
        "var Broken = []int{1\n,2}",
        "var Broken = []T{{A: 1\n},}",
        "var Broken = []int{1,,2}",
        "var Broken = func(){1,2}",
    ] {
        let text = format!("package sample\n{broken}\n// After is documented.\nvar After int\n");
        assert!(
            Locator::scan(&mut parser, &text, None).unwrap().is_none(),
            "{broken}"
        );
    }
}

#[test]
fn review_unfolded_lists_must_obey_go_semicolon_insertion() {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    for invalid in [
        "var Broken = []int{f()\n}",
        "var Other = []int{1 + 2\n}",
        "type Bad interface { M(x int\n) }",
        "var B = []int{,}",
        "type Bad interface { M(,) }",
        "type Bad Box[int\n]",
        "var V = []T{f() /*\n*/ ,}",
        "type Bad Box[int\n,string]",
    ] {
        let text = format!("package p\n{invalid}\nvar Show int\n");
        assert!(
            Locator::scan(&mut parser, &text, None).unwrap().is_none(),
            "{invalid}"
        );
    }
    let text =
        "package p\nvar Good = []int{f(), 1 + 2,\n}\ntype I interface{ M(x Box[int,\n],\n) }\n";
    assert!(Locator::scan(&mut parser, text, None).unwrap().is_some());
}

#[test]
fn review_many_distinct_headers_bound_parser_seeks_when_doubled() {
    use std::fmt::Write;
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    let mut previous = 0;
    for n in [8192, 16384] {
        let mut text = String::from("package p\n");
        for i in 1..=n {
            writeln!(text, "var V{i} = [{i}]int{{1}}").unwrap();
        }
        let mut metrics = ScanMetrics::default();
        let locator = Locator::scan_measured(&mut parser, &text, None, &mut metrics)
            .unwrap()
            .unwrap();
        assert_eq!(locator.entries.len(), n);
        assert!((2..=1024).contains(&metrics.proof_ranges));
        assert!(metrics.proof_batches >= 2);
        assert_eq!(metrics.proof_omitted_count, n);
        // Each array omits exactly one digit, each extra batch repeats
        // only the package clause. All intervening trivia must be present.
        assert_eq!(
            metrics.proof_bytes,
            text.len() - n + (metrics.proof_batches - 1) * "package p\n".len()
        );
        assert!(previous == 0 || metrics.proof_bytes < 3 * previous);
        previous = metrics.proof_bytes;
        println!(
            "distinct n={n} bytes={} ranges={} batches={} verify_ms={}",
            metrics.proof_bytes, metrics.proof_ranges, metrics.proof_batches, metrics.verify_ms
        );
        text.push_str("var Broken = []int{f()\n}\n");
        assert!(Locator::scan(&mut parser, &text, None).unwrap().is_none());
    }
}

#[test]
fn review_locator_weight_includes_spare_buckets_and_control_bytes() {
    let slot = size_of::<(Box<str>, Spec)>() + 1;
    assert_eq!(entry_bucket_bytes(0), 0);
    assert_eq!(entry_bucket_bytes(7), 8 * slot);
    assert_eq!(entry_bucket_bytes(8), 10 * slot);
    assert_eq!(entry_bucket_bytes(usize::MAX), usize::MAX);
}

#[test]
fn batched_proof_keeps_separators_imports_and_recovery_checks() {
    use std::fmt::Write;
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    let mut prefix = String::from("// header\npackage p\nimport x \"example.test/x\"\n");
    for i in 0..254 {
        writeln!(prefix, "func F{i}() {{ panic({i}) }}").unwrap();
    }
    let suffix =
        "// between\nvar (\n A = [2]int{1,2}\n B = [3]int{3}\n)\ntype End struct{ Elem x.E }\n";
    let good = format!("{prefix}{suffix}");
    let locator = Locator::scan(&mut parser, &good, None).unwrap().unwrap();
    assert_eq!(locator.proof_batches, 2);
    assert_eq!(locator.imports.len(), 1);
    assert!(locator.entries.contains_key("End"));
    for bad in [
        ")\n",
        "@\n",
        "/* unterminated",
        "var Bad = (1 + )\n",
        "type Bad struct { A int /*\n*/ B int }\n",
        "type Bad interface { A() /*\n*/ B() }\n",
        "var Bad = []int{f()\n}\n",
        "type Bad interface{ M(x int\n) }\n",
        "var Bad = []int{,}\n",
        "type Bad T[int\n]\n",
    ] {
        for text in [
            format!("{prefix}{bad}{suffix}"),
            format!("{prefix}{suffix}{bad}"),
        ] {
            assert!(
                Locator::scan(&mut parser, &text, None).unwrap().is_none(),
                "{bad}"
            );
        }
    }
    // A group cannot be cut in two even when it alone exceeds the limit.
    let mut group = format!("{prefix}var (\n");
    for i in 1..=2600 {
        writeln!(group, " X{i} = [{i}]int{{1}}").unwrap();
    }
    let good = format!("{group})\n{suffix}");
    let loc = Locator::scan(&mut parser, &good, None).unwrap().unwrap();
    assert!(loc.proof_batches >= 3 && loc.entries.contains_key("X2600"));
    let bad = format!("{group} Broken = []int{{f()\n}}\n)\n{suffix}");
    assert!(Locator::scan(&mut parser, &bad, None).unwrap().is_none());
}
