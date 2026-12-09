use std::collections::HashMap;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use lsp_types::{
    DocumentHighlightKind, SemanticToken, SemanticTokenModifier, SemanticTokenType, SemanticTokens,
    SemanticTokensLegend,
};

use tree_sitter::Node;

use super::{Editor, Occurrence, SymbolKind, descendants, document_highlight::access};
use crate::semantic::{
    ResolvedSymbol, Resolver,
    index::unreadable_candidate_source,
    source::{check_optional_cancelled, implicit_import_name},
};
use crate::symbols::SymbolKind as IndexedKind;
use crate::workspace::Package;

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

#[derive(Clone, Copy)]
struct Role {
    kind: SymbolKind,
    flags: u32,
}

impl Role {
    fn reference(kind: SymbolKind) -> Self {
        Self { kind, flags: 0 }
    }
}

impl From<Occurrence<'_>> for Role {
    fn from(symbol: Occurrence<'_>) -> Self {
        Self {
            kind: symbol.kind,
            flags: (if symbol.declaration { DECLARATION } else { 0 })
                | (if symbol.readonly { READONLY } else { 0 })
                | (if symbol.default_library {
                    DEFAULT_LIBRARY
                } else {
                    0
                }),
        }
    }
}

struct ImportBinding<'w> {
    package: Option<&'w Package>,
    ambiguous: bool,
}

struct WorkspaceRoles<'w, 'idx> {
    package: &'w Package,
    resolver: Resolver<'w, 'idx>,
    imports: HashMap<String, ImportBinding<'w>>,
}

impl<'w, 'idx> WorkspaceRoles<'w, 'idx> {
    fn new(
        editor: &Editor<'_>,
        package: &'w Package,
        mut resolver: Resolver<'w, 'idx>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        resolver.memoize_symbols();
        let mut imports = HashMap::new();
        for import in &editor.document.indexed().editor_names.raw_imports {
            check_optional_cancelled(cancelled)?;
            let target = resolver.workspace.resolve_import(package, &import.path);
            let name = import
                .alias
                .as_deref()
                .or_else(|| target.map(Package::name))
                .or_else(|| implicit_import_name(&import.path));
            if let Some(name) = name.filter(|name| !matches!(*name, "." | "_")) {
                imports
                    .entry(name.to_owned())
                    .and_modify(|binding: &mut ImportBinding| binding.ambiguous = true)
                    .or_insert(ImportBinding {
                        package: target,
                        ambiguous: false,
                    });
            }
        }
        Ok(Self {
            package,
            resolver,
            imports,
        })
    }

    fn role<'tree>(
        &mut self,
        editor: &Editor<'tree>,
        node: Node<'tree>,
        local: Option<Role>,
    ) -> Result<Option<Role>> {
        if local.is_some_and(|role| {
            role.flags & DECLARATION != 0
                || (role.flags & DEFAULT_LIBRARY == 0
                    && !matches!(
                        role.kind,
                        SymbolKind::Namespace | SymbolKind::Method | SymbolKind::Property
                    ))
        }) {
            return Ok(local);
        }
        if !matches!(
            node.kind(),
            "identifier"
                | "package_identifier"
                | "type_identifier"
                | "field_identifier"
                | "nil"
                | "true"
                | "false"
                | "iota"
        ) || node.is_missing()
            || editor.text(node) == "_"
        {
            return Ok(local);
        }
        let Some(parent) = editor.parent(node) else {
            return Ok(None);
        };
        let name = editor.text(node);
        let source = editor.document.indexed();
        let receiver = match parent.kind() {
            "selector_expression" if parent.child_by_field_name("field") == Some(node) => {
                parent.child_by_field_name("operand")
            }
            "qualified_type" if parent.child_by_field_name("name") == Some(node) => {
                parent.child_by_field_name("package")
            }
            _ => None,
        };
        let resolved = if let Some(receiver) = receiver {
            let qualifier = matches!(receiver.kind(), "identifier" | "package_identifier")
                .then(|| self.imports.get(editor.text(receiver)))
                .flatten()
                .filter(|_| editor.lexical_name(receiver).is_none());
            if let Some(import) = qualifier {
                let Some(package) = import.package else {
                    return Ok(None);
                };
                if import.ambiguous || !crate::semantic::is_exported(name) {
                    return Ok(None);
                }
                self.resolver.find_symbol(package, name, None)?
            } else if parent.kind() == "qualified_type" {
                None
            } else if let Some(ty) =
                self.resolver
                    .infer_type(self.package, source, receiver, 0, 0)?
            {
                self.resolver.member_selector(self.package, ty, name)?
            } else {
                // Local types inside a function may have no package-index identity.
                return Ok(local);
            }
        } else if let Some(value) = editor.literal_key_owner(node) {
            let Some(ty) = self.resolver.literal_type(self.package, source, value, 0)? else {
                return Ok(local);
            };
            if self.resolver.container(ty.clone())?.is_none() {
                if local.is_some_and(|role| role.kind == SymbolKind::Property) {
                    return Ok(local);
                }
                self.resolver
                    .member(self.package, &ty, name, false)?
                    .filter(|member| matches!(member.symbol.kind, IndexedKind::Value(_)))
            } else {
                let binding = editor.unqualified_symbol(node).map(Role::from);
                return self.unqualified_role(editor, name, binding);
            }
        } else {
            if node.kind() == "field_identifier" || editor.ambiguous_file_name(name) {
                return Ok(None);
            }
            return self.unqualified_role(editor, name, local);
        };
        match resolved {
            Some(symbol) => self.resolved_role(name, symbol).map(Some),
            None => Ok(None),
        }
    }

    fn unqualified_role(
        &mut self,
        editor: &Editor<'_>,
        name: &str,
        local: Option<Role>,
    ) -> Result<Option<Role>> {
        if local.is_some_and(|role| {
            role.flags & DEFAULT_LIBRARY == 0 && role.kind != SymbolKind::Namespace
        }) {
            return Ok(local);
        }
        if let Some(binding) = self.imports.get(name) {
            return Ok((!binding.ambiguous).then(|| Role::reference(SymbolKind::Namespace)));
        }
        match self
            .resolver
            .unqualified_symbol(self.package, editor.document.indexed(), name)?
        {
            Some(symbol) => self.resolved_role(name, symbol).map(Some),
            None => Ok(local.filter(|role| role.kind != SymbolKind::Namespace)),
        }
    }

    fn resolved_role(&mut self, name: &str, resolved: ResolvedSymbol<'_>) -> Result<Role> {
        let mut flags = 0;
        let kind = match resolved.symbol.kind {
            IndexedKind::Type => {
                let index = self.resolver.indexes.file_index(&resolved.file)?;
                match index.symbols.type_details(name) {
                    Some(ty) if ty.structure => SymbolKind::Struct,
                    Some(ty) if ty.interface => SymbolKind::Interface,
                    _ => SymbolKind::Type,
                }
            }
            IndexedKind::Function(_) if resolved.receiver.is_some() => SymbolKind::Method,
            IndexedKind::Function(_) => SymbolKind::Function,
            IndexedKind::Value(_) | IndexedKind::InferredValue { .. } => {
                if resolved.receiver.is_some() {
                    SymbolKind::Property
                } else {
                    if !resolved.symbol.addressable {
                        flags |= READONLY;
                    }
                    SymbolKind::Variable
                }
            }
        };
        Ok(Role { kind, flags })
    }
}

pub(super) fn tokens<'w>(
    editor: &Editor<'_>,
    context: Option<(&'w Package, Resolver<'w, '_>)>,
    cancelled: Option<&AtomicBool>,
) -> Result<SemanticTokens> {
    check_optional_cancelled(cancelled)?;
    let mut workspace = context
        .map(|(package, resolver)| WorkspaceRoles::new(editor, package, resolver, cancelled))
        .transpose()?;
    let mut data = Vec::new();
    for node in descendants(editor.root()) {
        check_optional_cancelled(cancelled)?;
        let local = editor.symbol(node).map(Role::from);
        let role = match &mut workspace {
            Some(workspace) => match workspace.role(editor, node, local) {
                Ok(role) => role,
                Err(error) if unreadable_candidate_source(&error) => local,
                Err(error) => return Err(error),
            },
            None => local,
        };
        let Some(role) = role else {
            continue;
        };
        let token_type = TYPES
            .iter()
            .position(|(kind, _)| *kind == role.kind)
            .unwrap() as u32;
        let mut modifiers = role.flags;
        if modifiers == 0 && access(editor, node, role.kind, false) == DocumentHighlightKind::WRITE
        {
            modifiers |= MODIFICATION;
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
    encode_deltas(&mut data, cancelled)?;
    Ok(SemanticTokens {
        result_id: None,
        data,
    })
}

fn encode_deltas(data: &mut Vec<SemanticToken>, cancelled: Option<&AtomicBool>) -> Result<()> {
    check_optional_cancelled(cancelled)?;
    data.sort_by_key(|token| (token.delta_line, token.delta_start));
    check_optional_cancelled(cancelled)?;
    let (mut previous_line, mut previous_start, mut previous_end) = (0, 0, 0);
    let mut write = 0;
    for read in 0..data.len() {
        if read % 256 == 0 {
            check_optional_cancelled(cancelled)?;
        }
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
    check_optional_cancelled(cancelled)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::semantic::large_file::FILE_BYTES;
    use crate::semantic::{
        Engine, QueryReadMemo, SemanticTokensInput, SemanticTokensWorker, SharedLoadPending,
    };
    use crate::test_support::TestProject;
    use crate::workspace::{CancelToken, path_key};

    fn run_semantic_tokens(
        engine: &Engine,
        path: &Path,
        worker: &mut SemanticTokensWorker,
    ) -> (SemanticTokensInput, QueryReadMemo, SemanticTokens) {
        let memo = QueryReadMemo::default();
        let cancel = CancelToken::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let input = engine.capture_semantic_tokens(path);
            match worker.run(&input, &memo, &cancel) {
                Ok((tokens, load, _)) => {
                    assert!(load.is_none());
                    return (input, memo, tokens);
                }
                Err(error) if error.is::<SharedLoadPending>() => {
                    let pending = error.downcast::<SharedLoadPending>().unwrap();
                    while !pending.ready() {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        assert!(
                            !remaining.is_zero(),
                            "semantic token dependency never became ready"
                        );
                        let _ = engine
                            .shared_disk_wake()
                            .recv_timeout(remaining.min(Duration::from_millis(10)));
                    }
                    assert!(Instant::now() < deadline, "semantic tokens never finished");
                }
                Err(error) => panic!("semantic token worker failed: {error:#}"),
            }
        }
    }

    #[test]
    fn semantic_tokens_verify_disk_declarations_before_delivery() {
        let project = TestProject::new();
        let text = "package sample\nvar _ = Dependency\n";
        let path = project.write("a.go", text);
        let dependency = project.write("b.go", "package sample\nconst Dependency = 1\n");
        let mut engine = Engine::new(project.root.clone());
        let workspace = project.workspace(&["a.go", "b.go"], false);
        assert!(engine.install_workspace(engine.workspace_load(), workspace));
        engine.open(path.clone(), text.into(), 1).unwrap();
        let mut worker = SemanticTokensWorker::default();
        let cancel = CancelToken::default();
        let (input, memo, before) = run_semantic_tokens(&engine, &path, &mut worker);
        assert!(input.validate_disk(&memo, &cancel).unwrap());
        assert_eq!(before, engine.semantic_tokens_full(&path).unwrap());

        fs::write(&dependency, "package sample\nvar Dependency = 100\n").unwrap();
        assert!(!input.validate_disk(&memo, &cancel).unwrap());

        let (input, memo, after) = run_semantic_tokens(&engine, &path, &mut worker);
        assert!(input.validate_disk(&memo, &cancel).unwrap());
        assert_ne!(after, before);
        fs::remove_file(dependency).unwrap();
        assert!(!input.validate_disk(&memo, &cancel).unwrap());
    }

    #[test]
    fn semantic_tokens_recheck_a_missing_selected_candidate() {
        let project = TestProject::new();
        let text = "package sample\nvar _ = Dependency\n";
        let path = project.write("a.go", text);
        let missing = project.write("b.go", "package sample\nconst Dependency = 1\n");
        let mut engine = Engine::new(project.root.clone());
        let workspace = project.workspace(&["a.go", "b.go"], false);
        assert!(engine.install_workspace(engine.workspace_load(), workspace));
        engine.open(path.clone(), text.into(), 1).unwrap();
        fs::remove_file(&missing).unwrap();

        let mut worker = SemanticTokensWorker::default();
        let (input, memo, before) = run_semantic_tokens(&engine, &path, &mut worker);
        let cancel = CancelToken::default();
        assert!(memo.touched_overlay(&path_key(&missing)));
        assert!(input.validate_disk(&memo, &cancel).unwrap());
        fs::write(&missing, "package sample\nconst Dependency = 987\n").unwrap();
        assert!(!input.validate_disk(&memo, &cancel).unwrap());

        let (_input, _memo, after) = run_semantic_tokens(&engine, &path, &mut worker);
        assert_ne!(before, after);
    }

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

        encode_deltas(&mut data, None).unwrap();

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

        let expected = tokens(&Editor::new(&full), None, None).unwrap();
        let actual = tokens(&Editor::new(&cropped), None, None).unwrap();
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
