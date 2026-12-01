use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use lsp_types::Position;

use super::*;
use crate::semantic::index::IndexedSource;
use crate::semantic::package_index::{
    FileOrdinals, PackageDeclFile, PackageLookup, PackageLookupFiles,
};
use crate::semantic::source::Source;
use crate::symbols::{Container, SymbolKind, TypeRefKind};

const SOURCE: &str = r#"//go:build linux || windows

// Package sample contains codec fixtures.
package sample
import (
    d "dep/path"
    _ "embed"
)
//go:embed example.txt
var Contents string
// Transform preserves its argument.
// Deprecated: use Convert.
func Transform[T interface{ ~int | ~string }](first T, rest ...T) (T, error) {
    return first, nil
}
type Sequence[T any] struct {
    Nested, Second struct { Deep map[string][]*d.Item[T] `json:"deep"` }
    Array [2 + 1]func(int) int
    Receiver <-chan T
    Sender chan<- T
}
func (*Sequence[T]) Method(consumer func(T)) {}
type Gate interface { d.Reader; Check() bool }
type Alias = d.Item[int]
const Int, Rune, Float, Complex, Text, Bool = -2, 'x', 2.5, 4i, "🙂", true
var Inferred, _ = Transform(1)
var Duplicate int
var Duplicate string
/*🙂*/ var AfterUnicode int
"#;

fn collect(path: &Path, text: &str) -> SharedDeclarations {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    let source = Source::parse(&mut parser, path.to_owned(), text.to_owned(), None).unwrap();
    SharedDeclarations::collect(&IndexedSource::new(source, None), &AtomicBool::new(false)).unwrap()
}

#[test]
fn file_round_trip_preserves_core_declarations_without_display_data() {
    let path = Path::new("fixtures/a.go");
    let original = collect(path, SOURCE);
    let bytes = encode_file(&original).unwrap();
    let restored = decode_file(&bytes, SOURCE.len() as u64).unwrap();
    assert_eq!(bytes, encode_file(&restored).unwrap());
    assert_eq!(bytes, encode_file(&collect(path, SOURCE)).unwrap());
    assert_eq!(restored.index.package_name, original.index.package_name);
    assert_eq!(
        restored.index.package_selection,
        original.index.package_selection
    );
    assert_eq!(restored.summary, original.summary);
    let ordinary_package_doc = "Package sample contains ordinary docs.";
    let ordinary_package = collect(
        path,
        &format!("// {ordinary_package_doc}\npackage sample\n"),
    );
    assert!(
        !encode_file(&ordinary_package)
            .unwrap()
            .windows(ordinary_package_doc.len())
            .any(|window| window == ordinary_package_doc.as_bytes())
    );
    assert!(
        !bytes
            .windows(b"Transform preserves its argument.".len())
            .any(|window| window == b"Transform preserves its argument.")
    );
    assert_eq!(
        restored.reliable_declarations,
        original.reliable_declarations
    );
    assert_eq!(
        restored.reliable_package_scope,
        original.reliable_package_scope
    );
    assert_eq!(
        restored.diagnostic_imports[0].decoded_path,
        original.diagnostic_imports[0].decoded_path
    );
    assert_eq!(
        restored.index.imports[0].alias,
        original.index.imports[0].alias
    );
    assert_eq!(restored.editor_names.imports, original.editor_names.imports);
    let outline = |declarations: &SharedDeclarations| {
        declarations
            .outline
            .declarations
            .iter()
            .map(|entry| {
                (
                    entry.name.clone(),
                    entry.kind,
                    entry.receiver.clone(),
                    entry.selection_range.clone(),
                    entry.direct_fields.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(outline(&restored), outline(&original));
    assert_eq!(
        restored
            .outline
            .declarations
            .iter()
            .filter(|entry| entry.name == "Duplicate")
            .count(),
        2
    );
    let structure = restored
        .outline
        .declarations
        .iter()
        .find(|entry| entry.name == "Sequence")
        .unwrap();
    assert_eq!(
        structure.direct_fields.as_ref(),
        ["Nested", "Second", "Array", "Receiver", "Sender"]
    );
    assert_eq!(
        &SOURCE.as_bytes()[structure.selection_range.clone()],
        b"Sequence"
    );
    let after = restored.index.symbols.declaration("AfterUnicode").unwrap();
    assert_eq!(
        after.range.start,
        Position::new((SOURCE.lines().count() - 1) as u32, 11)
    );

    let function = restored.index.symbols.declaration("Transform").unwrap();
    let SymbolKind::Function(signature) = &function.kind else {
        panic!("callable expected")
    };
    assert!(signature.variadic);
    assert_eq!(signature.type_parameters[0].constraint.terms.len(), 2);
    assert_eq!(signature.results.len(), 2);
    let ty = restored.index.symbols.member("Sequence", "Array").unwrap();
    let SymbolKind::Value(Some(ty)) = &ty.kind else {
        panic!("array expected")
    };
    let TypeRefKind::Container(container, _) = &ty.kind else {
        panic!("container expected")
    };
    let Container::Array { element, length } = container.as_ref() else {
        panic!("array expected")
    };
    assert_eq!(length.as_deref(), Some("2 + 1"));
    assert!(matches!(element.kind, TypeRefKind::Function(_)));
    let method = restored.index.symbols.member("Sequence", "Method").unwrap();
    assert!(method.pointer_receiver);
    assert_eq!(method.receiver_parameters, [Some("T".to_owned())]);

    for (spelling, kind) in [
        ("-2", Some("int")),
        ("'x'", Some("rune")),
        ("2.5", Some("float64")),
        ("4i", Some("complex128")),
        ("\"🙂\"", Some("string")),
        ("true", Some("bool")),
        ("Transform(1)", None),
    ] {
        let start = SOURCE.find(spelling).unwrap();
        assert_eq!(
            restored
                .initializer(&(start..start + spelling.len()))
                .unwrap()
                .untyped_default,
            kind
        );
    }
}

#[test]
fn package_round_trip_preserves_candidate_and_diagnostic_order() {
    let inputs = [
        (
            "z.go",
            "package sample\ntype Shape struct { Field int }\nfunc (Shape) Method() {}\nvar Shared int\n",
        ),
        (
            "a.go",
            "package sample\ntype Shared int\nfunc (Shape) Second() {}\n",
        ),
    ];
    let files = inputs.map(|(name, text)| {
        let path = PathBuf::from(name);
        PackageDeclFile {
            key: path.clone(),
            declarations: Arc::new(collect(&path, text)),
            path,
        }
    });
    let cancel = AtomicBool::new(false);
    let original = PackageDeclIndex::collect(&files, "sample", &cancel).unwrap();
    let bytes = encode_package(&original).unwrap();
    let restored = decode_package(&bytes).unwrap();
    assert_eq!(bytes, encode_package(&restored).unwrap());
    assert_eq!(restored.files, original.files);
    assert_eq!(restored.declarations, original.declarations);
    assert_eq!(restored.types, original.types);
    assert_eq!(
        restored.type_location("Shape"),
        Some((
            Path::new("z.go"),
            lsp_types::Range::new(Position::new(1, 5), Position::new(1, 10)),
        ))
    );
    assert!(restored.type_location("Shared").is_none());
    assert_eq!(restored.diagnostics.globals, original.diagnostics.globals);
    assert_eq!(
        restored.diagnostics.first_globals,
        original.diagnostics.first_globals
    );
    assert_eq!(
        restored.diagnostics.first_methods,
        original.diagnostics.first_methods
    );
    assert_eq!(
        restored.diagnostics.direct_fields,
        original.diagnostics.direct_fields
    );
    assert_eq!(restored.diagnostics.paths, original.diagnostics.paths);
    assert_eq!(
        restored.diagnostics.incomplete,
        original.diagnostics.incomplete
    );
    assert_eq!(restored.diagnostics.first_globals["Shared"], 0);
    assert_eq!(restored.diagnostics.paths[0], Path::new("a.go"));
    let restored = PackageLookupFiles::Indexed(Arc::new(restored));
    for (lookup, expected) in [
        (PackageLookup::Symbol("Shared", None), vec!["z.go", "a.go"]),
        (PackageLookup::Type("Shape"), vec!["z.go"]),
        (PackageLookup::Receiver("Shape"), vec!["z.go", "a.go"]),
        (PackageLookup::Symbol("Second", Some("Shape")), vec!["a.go"]),
        (PackageLookup::Symbol("missing", None), vec![]),
    ] {
        let found: Vec<_> = restored.iter(lookup).collect();
        assert_eq!(
            found,
            expected.into_iter().map(Path::new).collect::<Vec<_>>()
        );
    }
}

#[test]
fn wire_append_preserves_schema_three_string_order_and_prefix() {
    let value = vec!["é".to_owned(), "x".to_owned(), "é".to_owned()];
    let mut record = Vec::with_capacity(32);
    record.extend_from_slice(&[0xaa, 0xbb]);
    let mut scratch = Vec::with_capacity(32);
    let record_storage = record.as_ptr();
    let scratch_storage = scratch.as_ptr();
    wire::append(&value, &mut record, &mut scratch).unwrap();

    assert_eq!(record, [0xaa, 0xbb, 2, 2, 0xc3, 0xa9, 1, b'x', 3, 1, 2, 1]);
    assert_eq!(record.as_ptr(), record_storage);
    assert_eq!(scratch.as_ptr(), scratch_storage);
    assert_eq!(wire::decode::<Vec<String>>(&record[2..], None), Some(value));
}

#[test]
fn record_buffers_release_oversized_allocations_on_reset() {
    let mut buffers = RecordBuffers::default();
    let body = vec![b'x'; RETAINED_BUFFER_BYTES + 1];
    buffers
        .raw(RecordKind::File, &[1; 32], &[2; 32], b"stamp", &body)
        .unwrap();
    buffers.scratch.reserve(RETAINED_BUFFER_BYTES + 1);
    assert!(buffers.record.capacity() > RETAINED_BUFFER_BYTES);
    assert!(buffers.scratch.capacity() > RETAINED_BUFFER_BYTES);
    buffers.reset_scratch();
    assert_eq!(buffers.scratch.capacity(), 0);
    assert_eq!(
        decode_record(buffers.bytes(), RecordKind::File, &[1; 32])
            .unwrap()
            .body,
        body
    );
    buffers.reset();
    assert_eq!(buffers.capacities(), (0, 0));
}

#[test]
fn envelope_rejects_wrong_schema_length_checksum_kind_and_key() {
    let key = sha256(b"file locator");
    let revision = sha256(b"revision");
    for kind in [RecordKind::File, RecordKind::Package] {
        let bytes = encode_record(kind, &key, &revision, b"stamp", b"decl").unwrap();
        let record = decode_record(&bytes, kind, &key).unwrap();
        assert_eq!(record.revision, &revision);
        assert_eq!(record.metadata, b"stamp");
        assert_eq!(record.body, b"decl");
        let mut previous_schema = bytes.clone();
        previous_schema[8..10].copy_from_slice(&(SCHEMA_VERSION - 1).to_le_bytes());
        let hash = checksum(
            &previous_schema[..PREFIX_SIZE],
            &previous_schema[HEADER_SIZE..],
        );
        previous_schema[PREFIX_SIZE..HEADER_SIZE].copy_from_slice(&hash);
        assert!(decode_record(&previous_schema, kind, &key).is_none());
        for offset in [0, 8, 10, 11, 12, 16, 48, 80, bytes.len() - 1] {
            let mut damaged = bytes.clone();
            damaged[offset] ^= 1;
            assert!(
                decode_record(&damaged, kind, &key).is_none(),
                "offset {offset}"
            );
        }
        for size in 0..bytes.len() {
            assert!(
                decode_record(&bytes[..size], kind, &key).is_none(),
                "length {size}"
            );
        }
        assert!(decode_record(&bytes, kind, &revision).is_none());
    }
}

#[test]
fn malformed_body_cannot_publish_partially_decoded_declarations() {
    for bytes in [
        &[0xff; 16][..],
        &[0, 2],
        &[2, 1, b'x', 1, b'x'],
        &[1, 1, 0xff],
        &[0, 1, 1, 1],
    ] {
        assert!(decode_file(bytes, 100).is_none());
        assert!(decode_package(bytes).is_none());
    }
    let mut bytes = encode_file(&collect(
        Path::new("valid.go"),
        "package sample\ntype T int\n",
    ))
    .unwrap();
    assert!(decode_file(&bytes, 1).is_none());
    bytes.push(0);
    assert!(decode_file(&bytes, 100).is_none());
}

#[test]
fn package_rejects_postings_outside_the_file_and_diagnostic_vectors() {
    let path = PathBuf::from("fixture.go");
    let file = PackageDeclFile {
        key: path.clone(),
        declarations: Arc::new(collect(&path, "package sample\nvar Value int\n")),
        path,
    };
    let mut index = PackageDeclIndex::collect(&[file], "sample", &AtomicBool::new(false)).unwrap();
    index
        .declarations
        .insert("Value".into(), FileOrdinals::One(1));
    assert!(decode_package(&encode_package(&index).unwrap()).is_none());
    index
        .declarations
        .insert("Value".into(), FileOrdinals::One(0));
    index
        .diagnostics
        .first_globals
        .insert("Value".to_owned(), 1);
    assert!(decode_package(&encode_package(&index).unwrap()).is_none());
    index
        .diagnostics
        .first_globals
        .insert("Value".to_owned(), 0);
    index.diagnostics.paths[0] = PathBuf::from("foreign.go");
    assert!(decode_package(&encode_package(&index).unwrap()).is_none());
}

#[test]
fn restart_preserves_lexical_spellings_for_idle_implementation_preflight() {
    use crate::semantic::implementation::interface_probe::interface_spellings_cancellable;
    let input = r#"package p
import x "example.test/types"
type Alias = x.External
type Contract interface { Read(int) (int, error) }
func (Alias) Read(v int) (int, error) {
    type Local int
    return v, nil
}
"#;
    let spellings =
        interface_spellings_cancellable(input, &std::sync::atomic::AtomicBool::new(false));
    let before = spellings.as_ref().expect("valid spellings");
    assert!(before.has_local_types);
    assert!(!before.receiver_methods.is_empty());
    let encoded = encode_spellings(&spellings).expect("encodes spellings");
    assert!(decode_spellings(&encoded).unwrap() == spellings);
}
