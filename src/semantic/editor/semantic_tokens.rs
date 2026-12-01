use lsp_types::{
    DocumentHighlightKind, SemanticToken, SemanticTokenModifier, SemanticTokenType, SemanticTokens,
    SemanticTokensLegend,
};

use super::{Editor, SymbolKind, descendants, document_highlight::access};

const TYPES: [(SymbolKind, SemanticTokenType); 11] = [
    (SymbolKind::Namespace, SemanticTokenType::NAMESPACE),
    (SymbolKind::Type, SemanticTokenType::TYPE),
    (SymbolKind::Struct, SemanticTokenType::STRUCT),
    (SymbolKind::Interface, SemanticTokenType::INTERFACE),
    (SymbolKind::TypeParameter, SemanticTokenType::TYPE_PARAMETER),
    (SymbolKind::Parameter, SemanticTokenType::PARAMETER),
    (SymbolKind::Variable, SemanticTokenType::VARIABLE),
    (SymbolKind::Property, SemanticTokenType::PROPERTY),
    (SymbolKind::Function, SemanticTokenType::FUNCTION),
    (SymbolKind::Method, SemanticTokenType::METHOD),
    (SymbolKind::Label, SemanticTokenType::new("label")),
];

pub(crate) fn legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: TYPES.iter().map(|(_, token)| token.clone()).collect(),
        token_modifiers: vec![
            SemanticTokenModifier::DECLARATION,
            SemanticTokenModifier::READONLY,
            SemanticTokenModifier::DEFAULT_LIBRARY,
            SemanticTokenModifier::MODIFICATION,
        ],
    }
}

const DECLARATION: u32 = 1 << 0;
const READONLY: u32 = 1 << 1;
const DEFAULT_LIBRARY: u32 = 1 << 2;
const MODIFICATION: u32 = 1 << 3;

pub(super) fn tokens(editor: &Editor<'_>) -> SemanticTokens {
    let mut data = Vec::new();
    for node in descendants(editor.root()) {
        let Some(symbol) = editor.symbol(node) else {
            continue;
        };
        let token_type = TYPES
            .iter()
            .position(|(kind, _)| *kind == symbol.kind)
            .unwrap() as u32;
        let mut modifiers = 0;
        if symbol.declaration {
            modifiers |= DECLARATION;
        } else if !symbol.default_library
            && !symbol.readonly
            && access(editor, node, &symbol) == DocumentHighlightKind::WRITE
        {
            modifiers |= MODIFICATION;
        }
        if symbol.readonly {
            modifiers |= READONLY;
        }
        if symbol.default_library {
            modifiers |= DEFAULT_LIBRARY;
        }

        let mut offset = node.start_byte();
        for line in editor.text(node).split_inclusive('\n') {
            let content = line
                .strip_suffix('\n')
                .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line));
            if !content.is_empty() {
                let start = editor.position(offset);
                // Store absolute coordinates until the final delta pass.
                data.push(SemanticToken {
                    delta_line: start.line,
                    delta_start: start.character,
                    length: content.encode_utf16().count() as u32,
                    token_type,
                    token_modifiers_bitset: modifiers,
                });
            }
            offset += line.len();
        }
    }
    encode_deltas(&mut data);
    SemanticTokens {
        result_id: None,
        data,
    }
}

fn encode_deltas(data: &mut Vec<SemanticToken>) {
    data.sort_by_key(|token| (token.delta_line, token.delta_start));
    let (mut previous_line, mut previous_start, mut previous_end) = (0, 0, 0);
    let mut write = 0;
    for read in 0..data.len() {
        let token = data[read];
        let (line, start) = (token.delta_line, token.delta_start);
        let delta_line = line - previous_line;
        if delta_line == 0 && start < previous_end {
            continue;
        }
        let delta_start = if delta_line == 0 {
            start - previous_start
        } else {
            start
        };
        data[write] = SemanticToken {
            delta_line,
            delta_start,
            ..token
        };
        write += 1;
        (previous_line, previous_start, previous_end) = (line, start, start + token.length);
    }
    data.truncate(write);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::semantic::Engine;
    use crate::semantic::large_file::FILE_BYTES;
    use crate::test_support::TestProject;

    #[test]
    fn delta_encoding_compacts_in_place_and_keeps_the_first_equal_start() {
        let token =
            |delta_line, delta_start, length, token_type, token_modifiers_bitset| SemanticToken {
                delta_line,
                delta_start,
                length,
                token_type,
                token_modifiers_bitset,
            };
        let mut data = vec![
            token(5, 1, 2, 5, 8),
            token(2, 4, 3, 1, 1),
            token(2, 7, 1, 2, 2),
            token(2, 4, 8, 3, 4),
            token(0, 0, 1, 0, 1),
            token(2, 6, 8, 4, 2),
        ];
        let allocation = data.as_ptr();

        encode_deltas(&mut data);

        assert_eq!(data.as_ptr(), allocation);
        assert_eq!(
            data,
            [
                token(0, 0, 1, 0, 1),
                token(2, 4, 3, 1, 1),
                token(0, 3, 1, 2, 2),
                token(3, 1, 2, 5, 8),
            ],
        );
    }

    #[test]
    fn cropped_literals_keep_semantic_token_coordinates_and_modifiers() {
        let mut text = "package sample\r\nvar blob = []string{\r\n".to_owned();
        for _ in 0..8 {
            text.push('"');
            text.push_str(&"x".repeat(FILE_BYTES / 8));
            text.push_str("\",\r\n");
        }
        text.push_str(concat!(
            "}\r\n",
            "type Note struct{ Value int }\r\n",
            "const 雪 = 1\r\n",
            "func write(n *Note) { /* 😀 */ n.Value = len(blob) + 雪 }\r\n",
        ));
        let project = TestProject::new();
        let path = project.root.join("sample.go");
        let mut off = Engine::new(project.root.clone());
        let mut on = Engine::with_large_file_memory_for_test(
            project.root.clone(),
            true,
            FILE_BYTES,
            262_144,
        );
        off.open(path.clone(), text.clone(), 1).unwrap();
        on.open(path.clone(), text, 1).unwrap();
        for engine in [&mut off, &mut on] {
            let ready = engine
                .open_parse_wake()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            assert_eq!(
                engine.complete_open_parse(ready).unwrap().as_deref(),
                Some(path.as_path())
            );
        }
        let mut off_snapshot = off.snapshot();
        let full = off_snapshot.document(&path).unwrap().unwrap();
        let mut on_snapshot = on.snapshot();
        let cropped = on_snapshot.document(&path).unwrap().unwrap();
        assert_eq!(cropped.indexed().scalar_holes().len(), 1);

        let expected = tokens(&Editor::new(&full));
        let actual = tokens(&Editor::new(&cropped));
        assert_eq!(actual, expected);
        assert_eq!(actual.result_id, None);
        for modifier in [DECLARATION, READONLY, DEFAULT_LIBRARY, MODIFICATION] {
            assert!(
                actual
                    .data
                    .iter()
                    .any(|token| token.token_modifiers_bitset & modifier != 0)
            );
        }
    }
}
