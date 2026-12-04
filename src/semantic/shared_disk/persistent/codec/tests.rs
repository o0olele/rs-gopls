use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use lsp_types::{CompletionItemKind, Position, Range};

use super::*;
use crate::semantic::index::{CompletionMetadata, CompletionRow, IndexedSource};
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
    collect_file(path, text).0
}

fn collect_file(path: &Path, text: &str) -> (SharedDeclarations, DiagnosticOutline) {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    let source = Source::parse(&mut parser, path.to_owned(), text.to_owned(), None).unwrap();
    let outline =
        crate::symbols::collect_diagnostic_outline(&source.tree, &source.text, None).unwrap();
    let core =
        SharedDeclarations::collect(&IndexedSource::new(source, None), &AtomicBool::new(false))
            .unwrap();
    (core, outline)
}

#[test]
fn file_round_trip_preserves_core_declarations_and_completion_metadata_without_docs() {
    let path = Path::new("fixtures/a.go");
    let (original, original_outline) = collect_file(path, SOURCE);
    let bytes = encode_file(&original, &original_outline).unwrap();
    let (restored, restored_outline) = decode_file(&bytes, SOURCE.len() as u64).unwrap();
    assert_eq!(bytes, encode_file(&restored, &restored_outline).unwrap());
    let (cold, cold_outline) = collect_file(path, SOURCE);
    assert_eq!(bytes, encode_file(&cold, &cold_outline).unwrap());
    assert_eq!(restored.index.package_name, original.index.package_name);
    assert_eq!(
        restored.index.package_selection,
        original.index.package_selection
    );
    assert_eq!(restored.summary, original.summary);
    assert_eq!(restored.index.completion, original.index.completion);
    let ordinary_package_doc = "Package sample contains ordinary docs.";
    let (ordinary_package, ordinary_outline) = collect_file(
        path,
        &format!("// {ordinary_package_doc}\npackage sample\n"),
    );
    assert!(
        !encode_file(&ordinary_package, &ordinary_outline)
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
    let outline = |declarations: &DiagnosticOutline| {
        declarations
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
    assert_eq!(outline(&restored_outline), outline(&original_outline));
    assert_eq!(
        restored_outline
            .declarations
            .iter()
            .filter(|entry| entry.name == "Duplicate")
            .count(),
        2
    );
    let structure = restored_outline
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
    let transform = restored
        .index
        .completion_description(
            function.range,
            "Transform",
            CompletionItemKind::FUNCTION,
            true,
        )
        .unwrap();
    assert_eq!(transform.kind, CompletionItemKind::FUNCTION);
    assert_eq!(
        transform.label_suffix.as_deref(),
        Some("(first T, rest ...T)")
    );
    assert!(transform.deprecated && transform.has_parameters);
    let constant = restored.index.symbols.declaration("Int").unwrap();
    let constant = restored
        .index
        .completion_description(constant.range, "Int", CompletionItemKind::VARIABLE, false)
        .unwrap();
    assert_eq!(constant.kind, CompletionItemKind::CONSTANT);
    assert_eq!(constant.detail.as_deref(), Some("const Int"));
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
    assert_eq!(method.receiver_parameters.as_ref(), [Some("T".to_owned())]);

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
    let original = PackageDeclIndex::collect(&files, &cancel).unwrap();
    let bytes = encode_package(&original).unwrap();
    let restored = decode_package(&bytes).unwrap();
    assert_eq!(bytes, encode_package(&restored.index).unwrap());
    assert!(restored.diagnostics.is_none());
    let restored = restored.index;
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
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    let diagnostics = crate::semantic::diagnostics::DiagnosticPackageNames::collect(
        &original.files,
        "sample",
        Some(&cancel),
        |path| {
            let (_, text) = inputs
                .iter()
                .find(|(file, _)| Path::new(file) == path)
                .unwrap();
            let source = Source::parse(&mut parser, path.to_owned(), (*text).to_owned(), None)?;
            crate::symbols::collect_diagnostic_outline(&source.tree, &source.text, Some(&cancel))
                .map(Arc::new)
                .map(Some)
        },
    )
    .unwrap();
    let legacy = package::PackageRecord {
        index: original,
        diagnostics: Some(diagnostics),
    };
    let legacy_bytes = wire::encode(&package::PackageWire::Borrowed(
        &legacy.index,
        legacy.diagnostics.as_ref(),
    ))
    .unwrap();
    let restored_legacy = decode_package(&legacy_bytes).unwrap();
    assert_eq!(
        legacy_bytes,
        wire::encode(&package::PackageWire::Borrowed(
            &restored_legacy.index,
            restored_legacy.diagnostics.as_ref()
        ))
        .unwrap()
    );
    let diagnostic = restored_legacy.diagnostics.unwrap();
    let original_diagnostic = legacy.diagnostics.unwrap();
    assert_eq!(diagnostic.globals, original_diagnostic.globals);
    assert_eq!(diagnostic.first_globals, original_diagnostic.first_globals);
    assert_eq!(diagnostic.first_methods, original_diagnostic.first_methods);
    assert_eq!(diagnostic.direct_fields, original_diagnostic.direct_fields);
    assert_eq!(diagnostic.paths, original_diagnostic.paths);
    assert_eq!(diagnostic.incomplete, original_diagnostic.incomplete);
    assert_eq!(diagnostic.first_globals["Shared"], 0);
    assert_eq!(diagnostic.paths[0], Path::new("a.go"));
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
fn wire_append_preserves_string_order_and_prefix() {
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
    assert_eq!(SCHEMA_VERSION, 5);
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
fn file_export_summary_is_independently_decodable_and_rejects_invalid_rows() {
    let (core, outline) = collect_file(
        Path::new("names.go"),
        "package sample\ntype Public int\nvar Éxport int\nvar private int\n",
    );
    let key = sha256(b"name locator");
    let source = super::super::SourceRevision {
        stamp: [0; 32],
        source_sha256: [0; 32],
        journal: None,
    };
    let mut buffers = RecordBuffers::default();
    buffers
        .file(&key, &[0; 32], source, 0, &None, &core, &outline)
        .unwrap();
    let record = decode_record(buffers.bytes(), RecordKind::File, &key).unwrap();
    let without_body =
        encode_record(RecordKind::File, &key, &[0; 32], record.metadata, &[255]).unwrap();
    let record = decode_record(&without_body, RecordKind::File, &key).unwrap();
    let mut metadata = record.metadata;
    super::super::decode_revision(&mut metadata).unwrap();
    let (names, spellings) = split_file_metadata(metadata).unwrap();
    let exports = decode_export_names(names).unwrap().unwrap();
    assert_eq!(
        exports.iter().collect::<Vec<_>>(),
        [("Public", true), ("Éxport", false)]
    );
    assert!(decode_spellings(spellings).unwrap().is_none());
    assert!(decode_file(record.body, 100).is_none());

    for rows in [
        [("Zulu", false), ("Alpha", false)],
        [("Alpha", true), ("Alpha", false)],
        [("Alpha", true), ("private", false)],
    ] {
        let names = ExportNames::from_sorted(rows).map(Arc::new);
        assert!(decode_export_names(&wire::encode(&names).unwrap()).is_none());
    }
    let invalid_offset = Some(Arc::new(ExportNames {
        text: "É".into(),
        rows: Box::new([ExportName {
            start: 0,
            end: 1,
            is_type: false,
        }]),
    }));
    assert!(decode_export_names(&wire::encode(&invalid_offset).unwrap()).is_none());
    let mut invalid_flag = names.to_vec();
    *invalid_flag.last_mut().unwrap() = 2;
    assert!(decode_export_names(&invalid_flag).is_none());
    assert!(split_file_metadata(&[u8::MAX; 4]).is_none());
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
    let (core, outline) = collect_file(Path::new("valid.go"), "package sample\ntype T int\n");
    let mut bytes = encode_file(&core, &outline).unwrap();
    assert!(decode_file(&bytes, 1).is_none());
    bytes.push(0);
    assert!(decode_file(&bytes, 100).is_none());
}

#[test]
fn boxed_receiver_parameters_keep_the_v4_vector_encoding() {
    for previous in [Vec::new(), vec![Some("T".to_owned()), None]] {
        let legacy = wire::encode(&previous).unwrap();
        let boxed = previous.into_boxed_slice();
        assert_eq!(wire::encode(&boxed).unwrap(), legacy);
        assert_eq!(
            wire::decode::<Box<[Option<String>]>>(&legacy, None),
            Some(boxed),
        );
    }
}

#[test]
fn malformed_completion_metadata_is_rejected() {
    let row = |start, detail_id, flags| CompletionRow {
        range: Range::new(Position::new(0, start), Position::new(0, start + 1)),
        detail_id,
        suffix_id: 0,
        flags,
    };
    let table = |rows: Vec<CompletionRow>, offsets: &[u32], text: &str| CompletionMetadata {
        rows: rows.into_boxed_slice(),
        offsets: offsets.into(),
        text: text.into(),
    };
    let valid = table(vec![row(0, 1, 0), row(1, 0, 0)], &[0, 2], "é");
    let bytes = wire::encode(&valid).unwrap();
    assert_eq!(
        wire::decode::<CompletionMetadata>(&bytes, Some(2)),
        Some(valid)
    );
    assert!(wire::decode::<CompletionMetadata>(&bytes, Some(1)).is_none());
    assert!(wire::decode::<CompletionMetadata>(&bytes[..bytes.len() - 1], Some(2)).is_none());
    for invalid in [
        table(vec![row(0, 1, 0), row(0, 0, 0)], &[0, 2], "é"),
        table(vec![row(1, 1, 0), row(0, 0, 0)], &[0, 2], "é"),
        table(vec![row(0, 2, 0)], &[0, 2], "é"),
        table(vec![row(0, 1, 0x80)], &[0, 2], "é"),
        table(vec![row(0, 1, 0)], &[0, 1, 2], "é"),
        table(vec![row(0, 1, 0)], &[0, 1, 2], "aa"),
        table(vec![row(0, 1, 0)], &[0, 1], "ab"),
    ] {
        let bytes = wire::encode(&invalid).unwrap();
        assert!(wire::decode::<CompletionMetadata>(&bytes, Some(2)).is_none());
    }
    // A table cannot reserve space for more entries than the record contains.
    assert!(wire::decode::<CompletionMetadata>(&[0, 0xff, 0xff, 0x0f], None).is_none());
}

#[test]
fn package_rejects_postings_outside_the_file_and_diagnostic_vectors() {
    let path = PathBuf::from("fixture.go");
    let file = PackageDeclFile {
        key: path.clone(),
        declarations: Arc::new(collect(&path, "package sample\nvar Value int\n")),
        path,
    };
    let mut index = PackageDeclIndex::collect(&[file], &AtomicBool::new(false)).unwrap();
    index
        .declarations
        .insert("Value".into(), FileOrdinals::One(1));
    assert!(decode_package(&encode_package(&index).unwrap()).is_none());
    index
        .declarations
        .insert("Value".into(), FileOrdinals::One(0));
    let mut record = package::PackageRecord {
        index,
        diagnostics: Some(crate::semantic::diagnostics::DiagnosticPackageNames {
            paths: vec![PathBuf::from("fixture.go")],
            first_globals: [("Value".to_owned(), 1)].into(),
            ..Default::default()
        }),
    };
    assert!(
        decode_package(
            &wire::encode(&package::PackageWire::Borrowed(
                &record.index,
                record.diagnostics.as_ref()
            ))
            .unwrap()
        )
        .is_none()
    );
    let diagnostics = record.diagnostics.as_mut().unwrap();
    diagnostics.first_globals.insert("Value".to_owned(), 0);
    diagnostics.paths[0] = PathBuf::from("foreign.go");
    assert!(
        decode_package(
            &wire::encode(&package::PackageWire::Borrowed(
                &record.index,
                record.diagnostics.as_ref()
            ))
            .unwrap()
        )
        .is_none()
    );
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
