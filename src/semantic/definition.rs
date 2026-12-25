use std::path::{Path, PathBuf};

use anyhow::Result;
use lsp_types::{Position, Range};

use super::navigation_trace::{NavigationKind, NavigationProbe, active, record, sample};
use super::query::QueryProgress;
use super::snapshot::{DocumentSnapshot, EngineSnapshot};
use super::source::{ReferenceQuery, is_declaration_name, is_test_source};
use super::{Engine, QueryReadMemo};
use crate::symbols::{TypeRefKind, type_ref};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DefinitionKind {
    Declaration,
    Type,
}

type DefinitionProgress = QueryProgress<Option<(PathBuf, Range)>>;

impl Engine {
    #[cfg(test)]
    pub(crate) fn definition(
        &mut self,
        path: &Path,
        position: Position,
        kind: DefinitionKind,
    ) -> Result<DefinitionProgress> {
        self.definition_query(path, position, kind, None)
    }

    pub(crate) fn definition_foreground(
        &mut self,
        path: &Path,
        position: Position,
        kind: DefinitionKind,
        memo: &QueryReadMemo,
    ) -> Result<DefinitionProgress> {
        self.definition_query(path, position, kind, Some(memo))
    }

    fn definition_query(
        &mut self,
        path: &Path,
        position: Position,
        kind: DefinitionKind,
        memo: Option<&QueryReadMemo>,
    ) -> Result<DefinitionProgress> {
        let probe = active(NavigationKind::Definition);
        let probe = probe.as_deref();
        let _exec = sample(probe, |counts| &mut counts.exec);
        record(probe, |counts| counts.definition_route = "empty");
        let mut snapshot = self.state.snapshot(self.include_tests);
        if let Some(memo) = memo {
            snapshot = snapshot.with_foreground(memo);
        }
        let Some(document) = snapshot.navigation_document(path, probe)? else {
            return Ok(QueryProgress::Ready(None));
        };
        let progress = snapshot.resolve_definition(&document, position, kind, probe);
        self.include_tests = snapshot.load_for(false).include_tests;
        progress
    }
}

fn local_declaration(
    document: &DocumentSnapshot<'_>,
    reference: ReferenceQuery<'_>,
) -> Option<(PathBuf, Range)> {
    let ReferenceQuery::Name(name) = reference else {
        return None;
    };
    let declaration = if is_declaration_name(name) {
        name
    } else {
        document.lexical_binding(name)?.name
    };
    Some((
        document.path().to_owned(),
        document.byte_range(declaration.byte_range()),
    ))
}

// 先排除局部遮蔽和普通变量，避免为不适用的选择器请求文件索引。
fn direct_receiver_selector<'a>(
    document: &'a DocumentSnapshot<'_>,
    reference: ReferenceQuery<'_>,
) -> Option<(String, &'a str)> {
    let ReferenceQuery::Member { receiver, name } = reference else {
        return None;
    };
    if receiver.kind() != "identifier" {
        return None;
    }
    let binding = document.lexical_binding(receiver)?;
    let parameters = binding.name.parent()?.parent()?;
    if binding.scope?.child_by_field_name("receiver")? != parameters {
        return None;
    }
    let ty = type_ref(binding.explicit_type?, document.text(), &|node| {
        document.byte_range(node.byte_range())
    })?;
    let TypeRefKind::Named(owner) = ty.kind else {
        return None;
    };
    if owner.qualifier.is_some() || ty.pointers > 1 {
        return None;
    }
    Some((owner.name, &document.text()[name.byte_range()]))
}

impl EngineSnapshot<'_> {
    #[cfg(test)]
    pub(crate) fn resolve_name(
        &mut self,
        document: &DocumentSnapshot<'_>,
        position: Position,
    ) -> Result<DefinitionProgress> {
        self.resolve_definition(document, position, DefinitionKind::Declaration, None)
    }

    #[cfg(test)]
    pub(crate) fn resolve_type_definition(
        &mut self,
        document: &DocumentSnapshot<'_>,
        position: Position,
    ) -> Result<DefinitionProgress> {
        self.resolve_definition(document, position, DefinitionKind::Type, None)
    }

    fn resolve_definition(
        &mut self,
        document: &DocumentSnapshot<'_>,
        position: Position,
        kind: DefinitionKind,
        probe: Option<&NavigationProbe>,
    ) -> Result<DefinitionProgress> {
        let Some(reference) = document.indexed().reference_at(position) else {
            return Ok(QueryProgress::Ready(None));
        };
        if kind == DefinitionKind::Declaration
            && let Some(location) = local_declaration(document, reference)
        {
            record(probe, |counts| counts.definition_route = "local");
            return Ok(QueryProgress::Ready(Some(location)));
        }
        let require_tests = is_test_source(document.path());
        self.note_test_requirement(require_tests);
        let package = self.package_for(document, require_tests);
        // 没有可用包时统一提供文件内跳转，包括包图加载后被构建标签排除的文件。
        if kind == DefinitionKind::Declaration
            && !matches!(package, QueryProgress::Ready(Some(_)))
            && let Some((owner, name)) = direct_receiver_selector(document, reference)
            && let Some(member) = self
                .navigation_symbols(document.indexed())?
                .symbols
                .member(&owner, name)
        {
            record(probe, |counts| counts.definition_route = "local");
            let target = (document.path().to_owned(), member.range);
            return Ok(QueryProgress::Ready(Some(target)));
        }
        let package = match package {
            QueryProgress::Ready(Some(package)) => package,
            QueryProgress::Ready(None) => return Ok(QueryProgress::Ready(None)),
            QueryProgress::Pending(load) => {
                record(probe, |counts| counts.workspace_wait());
                return Ok(QueryProgress::Pending(load));
            }
            QueryProgress::Searching(task) => match task {},
        };
        let workspace = self.workspace().expect("a package belongs to a workspace");
        let root = self.root();
        let mut resolver = self.resolver(workspace);
        resolver.indexes.navigation = probe;
        let source = document.indexed();
        let location = match kind {
            DefinitionKind::Declaration => {
                resolver.declaration_location(package, source, reference, root)
            }
            DefinitionKind::Type => resolver.type_definition(package, source, reference, root),
        }?;
        if let Some((path, _)) = &location {
            record(probe, |counts| {
                if counts.definition_route == "empty" {
                    let cross_package = workspace.package_of_file(path).is_some_and(|target| {
                        target.directory_and_name() != package.directory_and_name()
                    });
                    counts.definition_route = if cross_package {
                        "cross_package"
                    } else {
                        "same_package"
                    };
                }
            });
        }
        Ok(QueryProgress::Ready(location))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestProject;

    #[test]
    fn direct_receiver_members_resolve_before_workspace_load() {
        let project = TestProject::new();
        let text = concat!(
            "package sample\n",
            "type Box[T any] struct { /* 😀 */ Item T }\n",
            "func (b Box[T]) Read() T { return b.Item }\n",
            "func (b *Box[T]) Use() { _ = b.Read() }\n",
        );
        let path = project.write("sample.go", text);
        let mut engine = Engine::new(project.root.clone());
        engine.open(path.clone(), text.into(), 1).unwrap();
        for loaded in [false, true] {
            if loaded {
                assert!(engine.install_workspace(
                    engine.workspace_load(),
                    project.workspace(&["sample.go"], false),
                ));
            }
            for (line, column, target_line, start) in [(2, 36, 1, 34), (3, 31, 2, 16)] {
                let query = engine
                    .definition(
                        &path,
                        Position::new(line, column),
                        DefinitionKind::Declaration,
                    )
                    .unwrap();
                let QueryProgress::Ready(Some((file, range))) = query else {
                    panic!("expected definition on line {line}, loaded={loaded}");
                };
                assert_eq!(file, path);
                assert_eq!(
                    range,
                    Range::new(
                        Position::new(target_line, start),
                        Position::new(target_line, start + 4),
                    )
                );
            }
        }
    }

    #[test]
    fn excluded_file_keeps_direct_receiver_definition_after_graph_install() {
        let project = TestProject::new();
        project.write("active.go", "package sample\n");
        let text = concat!(
            "//go:build ignore\n\n",
            "package sample\n",
            "type Box struct { Item int }\n",
            "func (b Box) Read() int { return b.Item }\n",
        );
        let path = project.write("excluded.go", text);
        let mut engine = Engine::new(project.root.clone());
        engine.open(path.clone(), text.into(), 1).unwrap();
        for loaded in [false, true] {
            if loaded {
                let graph = project.workspace(&["active.go"], false);
                assert!(graph.package_of_file(&path).is_none());
                assert!(engine.install_workspace(engine.workspace_load(), graph));
            }
            let result = engine
                .definition(&path, Position::new(4, 35), DefinitionKind::Declaration)
                .unwrap();
            let QueryProgress::Ready(Some((file, range))) = result else {
                panic!("expected a file-local definition, loaded={loaded}");
            };
            assert_eq!(file, path);
            assert_eq!(
                range,
                Range::new(Position::new(3, 18), Position::new(3, 22))
            );
        }
    }

    #[test]
    fn indirect_and_shadowed_selectors_still_require_the_graph() {
        let project = TestProject::new();
        let text = concat!(
            "package sample\n",
            "type Base struct { Promoted int }\n",
            "type Box struct { Base; Item int }\n",
            "func (b *Box) Use(other Box) {\n",
            "  _ = b.Promoted\n",
            "  _ = b.Other()\n",
            "  _ = other.Item\n",
            "  { b := struct{ Item int }{}; _ = b.Item }\n",
            "  _ = func(b Box) int { return b.Item }\n",
            "  _ = b.Item\n",
            "}\n",
        );
        let path = project.write("sample.go", text);
        let mut engine = Engine::new(project.root.clone());
        engine.open(path.clone(), text.into(), 1).unwrap();
        for (line, code) in text.lines().enumerate().skip(4).take(5) {
            let column = code.rfind('.').unwrap() + 1;
            let position = Position::new(line as u32, column as u32);
            let query = engine
                .definition(&path, position, DefinitionKind::Declaration)
                .unwrap();
            assert!(matches!(query, QueryProgress::Pending(_)), "{code}");
        }
        let query = engine
            .definition(&path, Position::new(9, 8), DefinitionKind::Type)
            .unwrap();
        assert!(matches!(query, QueryProgress::Pending(_)));
    }
}
