use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Result, ensure};

use super::model::DiagnosticDocumentRevision;
use super::retention::{DeliveredReport, DiagnosticSource};
use super::{
    DiagnosticReport, DiagnosticSnapshotKey, DiagnosticStage, Stages, analyze, analyze_stage1,
    snapshot_key_for_path,
};
use crate::go_environment::GoEnvironment;
use crate::semantic::disk_selection::DiskPackageSelection;
use crate::semantic::index::IndexedSourceRevision;
use crate::semantic::shared_disk::SharedDiskCache;
use crate::semantic::snapshot::DocumentSnapshot;
use crate::semantic::source::{check_cancelled, is_test_source};
use crate::semantic::{Engine, GraphChanges};
use crate::workspace::{DiagnosticFileObservation, Workspace, WorkspaceLoad, path_key};

pub(crate) enum DiagnosticsPreparation<'a> {
    Pending(WorkspaceLoad),
    Ready(&'a DiagnosticReport),
    Cold(DiagnosticSnapshotKey),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreviewUnavailable {
    Cancelled,
    DiskRevisionChanged,
    LargeFileRetentionBudget,
    RetainedPackageContextUnavailable,
    RetainedRangeUnmappable,
    RetainedDependenciesChanged,
    RetentionMergeFailed,
    AnalysisFailed,
    ReportKeyMismatch,
    ReportStageMismatch,
    IncompleteContext,
    ReportEvicted,
    ReportReplaced,
    NoEligibleSubscriber,
}

impl PreviewUnavailable {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::DiskRevisionChanged => "disk_revision_changed",
            Self::LargeFileRetentionBudget => "large_file_retention_budget",
            Self::RetainedPackageContextUnavailable => "retained_package_context_unavailable",
            Self::RetainedRangeUnmappable => "retained_range_unmappable",
            Self::RetainedDependenciesChanged => "retained_dependencies_changed",
            Self::RetentionMergeFailed => "retention_merge_failed",
            Self::AnalysisFailed => "analysis_failed",
            Self::ReportKeyMismatch => "report_key_mismatch",
            Self::ReportStageMismatch => "report_stage_mismatch",
            Self::IncompleteContext => "incomplete_context",
            Self::ReportEvicted => "report_evicted",
            Self::ReportReplaced => "report_replaced",
            Self::NoEligibleSubscriber => "no_eligible_subscriber",
        }
    }
}

pub(super) enum DiagnosticAnalysis {
    Report(DiagnosticReport),
    Unavailable(PreviewUnavailable),
}

pub(crate) struct DiagnosticInput {
    key: DiagnosticSnapshotKey,
    path: PathBuf,
    roots: Vec<PathBuf>,
    environment: GoEnvironment,
    workspace: Option<Arc<Workspace>>,
    shared_disk: Arc<SharedDiskCache>,
    overlays: HashMap<PathBuf, IndexedSourceRevision>,
    new_documents: HashSet<PathBuf>,
    file_changes: Arc<HashMap<PathBuf, DiagnosticFileObservation>>,
    package_views: Option<CapturedPackageViews>,
    delivered: Option<DeliveredReport>,
}

struct CapturedPackageViews {
    graph: u64,
    epoch: u64,
    graph_changes: GraphChanges,
    overlay_selections: HashMap<PathBuf, DiskPackageSelection>,
    blocked_paths: HashSet<PathBuf>,
}

impl Engine {
    pub(crate) fn diagnostic_key(&mut self, path: &Path) -> Result<DiagnosticSnapshotKey> {
        ensure!(
            path.extension().is_some_and(|extension| extension == "go"),
            "expected a Go document"
        );
        Ok(snapshot_key_for_path(&self.snapshot(), path)?)
    }

    pub(crate) fn prepare_diagnostics(
        &mut self,
        path: &Path,
        allow_partial: bool,
    ) -> Result<DiagnosticsPreparation<'_>> {
        self.include_tests |= is_test_source(path);
        let key = self.diagnostic_key(path)?;
        if key.partial && !allow_partial {
            return Ok(DiagnosticsPreparation::Pending(self.workspace_load()));
        }
        if let Some(report) = self.diagnostics_cache.get_complete(&key) {
            return Ok(DiagnosticsPreparation::Ready(report));
        }
        Ok(DiagnosticsPreparation::Cold(key))
    }

    pub(crate) fn open_document_version(&self, path: &Path) -> Option<i32> {
        self.open_document_identity(path)
            .map(|(_, version)| version)
    }

    pub(crate) fn diagnostic_document_len(&self, path: &Path) -> usize {
        self.state
            .documents
            .get(&path_key(path))
            .map(|source| source.text.len())
            .or_else(|| std::fs::metadata(path).ok()?.len().try_into().ok())
            .unwrap_or(0)
    }

    pub(crate) fn capture_diagnostics(
        &self,
        path: &Path,
        key: DiagnosticSnapshotKey,
    ) -> DiagnosticInput {
        let (overlays, new_documents) = if key.partial {
            let overlays = self
                .state
                .documents
                .get_key_value(&key.path_key)
                .into_iter()
                .map(|(path, source)| (path.clone(), source.revision()))
                .collect();
            (overlays, HashSet::new())
        } else {
            let overlays = self
                .state
                .documents
                .iter()
                .map(|(path, source)| (path.clone(), source.revision()))
                .collect();
            (overlays, self.state.new_documents.clone())
        };
        let delivered = self.diagnostics_cache.delivered(&key.path_key).cloned();
        let package_views = if key.partial {
            None
        } else {
            self.state
                .shared_disk
                .package_view_epoch()
                .map(|epoch| CapturedPackageViews {
                    graph: self.state.completion_graph_generation,
                    epoch,
                    graph_changes: self.state.graph_changes.clone(),
                    overlay_selections: self
                        .state
                        .documents
                        .keys()
                        .filter_map(|path| {
                            self.state
                                .disk_package_selections
                                .get(path)
                                .map(|selection| (path.clone(), selection.clone()))
                        })
                        .collect(),
                    blocked_paths: self
                        .state
                        .pending_package_watches
                        .iter()
                        .chain(self.state.pending_documents.keys())
                        .cloned()
                        .collect(),
                })
        };
        DiagnosticInput {
            workspace: if key.partial {
                None
            } else {
                self.state.workspace.clone()
            },
            shared_disk: self.state.shared_disk.clone(),
            key,
            path: path.to_owned(),
            roots: self.state.roots.clone(),
            environment: self.state.environment.clone(),
            overlays,
            new_documents,
            file_changes: self.state.diagnostic_file_changes.clone(),
            package_views,
            delivered,
        }
    }

    pub(crate) fn install_diagnostic_report(&mut self, report: DiagnosticReport) {
        self.diagnostics_cache.insert(report);
    }

    pub(crate) fn diagnostic_report_for_key(
        &self,
        key: &DiagnosticSnapshotKey,
    ) -> Option<&DiagnosticReport> {
        self.diagnostics_cache.get(key)
    }

    pub(crate) fn mark_diagnostic_report_delivered(&mut self, key: &DiagnosticSnapshotKey) {
        if let DiagnosticDocumentRevision::Open {
            version,
            open_generation,
            fingerprint,
            content_revision,
        } = key.revision
            && let Some(source) = self.state.documents.get(&key.path_key)
            && source.open_generation == open_generation
            && source.document_version == Some(version)
            && source.fingerprint() == fingerprint
            && source.content_revision == content_revision
        {
            self.diagnostics_cache
                .mark_delivered(key, DiagnosticSource::capture(source));
        }
    }
}

impl DiagnosticInput {
    #[cfg(test)]
    pub(crate) fn analyze(self, cancelled: &AtomicBool) -> Result<Option<DiagnosticReport>> {
        self.analyze_at_stage(DiagnosticStage::Stage2, cancelled)
    }

    #[cfg(test)]
    pub(crate) fn analyze_at_stage(
        self,
        stage: DiagnosticStage,
        cancelled: &AtomicBool,
    ) -> Result<Option<DiagnosticReport>> {
        self.analyze_with_stages(stage, cancelled, &mut None, &mut None)
    }

    pub(crate) fn analyze_with_stages(
        self,
        stage: DiagnosticStage,
        cancelled: &AtomicBool,
        stages: &mut Option<Stages>,
        preview_reason: &mut Option<PreviewUnavailable>,
    ) -> Result<Option<DiagnosticReport>> {
        let result = self.compute(stage, cancelled, stages);
        if check_cancelled(cancelled).is_err() {
            *preview_reason = Some(PreviewUnavailable::Cancelled);
            return Ok(None);
        }
        match result? {
            DiagnosticAnalysis::Report(report) => Ok(Some(report)),
            DiagnosticAnalysis::Unavailable(reason) => {
                *preview_reason = Some(reason);
                Ok(None)
            }
        }
    }

    fn compute(
        self,
        stage: DiagnosticStage,
        cancelled: &AtomicBool,
        stages: &mut Option<Stages>,
    ) -> Result<DiagnosticAnalysis> {
        check_cancelled(cancelled)?;
        let mut engine = Engine::with_shared_disk(self.roots, self.environment, self.shared_disk);
        engine.state.workspace = self.workspace;
        engine.state.new_documents = self.new_documents;
        engine.state.diagnostic_file_changes = self.file_changes;
        let package_view_epoch = self.package_views.map(|views| {
            engine.state.completion_graph_generation = views.graph;
            engine.state.graph_changes = views.graph_changes;
            engine.state.disk_package_selections = views.overlay_selections;
            engine.state.pending_package_watches = views.blocked_paths;
            views.epoch
        });
        engine.state.documents = self
            .overlays
            .into_iter()
            .map(|(path, revision)| (path, revision.into_indexed()))
            .collect();
        if !engine.state.documents.contains_key(&self.key.path_key) {
            let source = engine.state.shared_disk.load(
                &mut engine.state.parser,
                &self.path,
                Some(cancelled),
                None,
            )?;
            if let DiagnosticDocumentRevision::Disk { stamp, .. } = self.key.revision
                && source.text.stamp != Some(stamp)
            {
                return Ok(DiagnosticAnalysis::Unavailable(
                    PreviewUnavailable::DiskRevisionChanged,
                ));
            }
            engine
                .state
                .documents
                .insert(self.key.path_key.clone(), source.into_indexed());
        }
        let mut snapshot = engine
            .snapshot()
            .with_package_view_epoch(package_view_epoch);
        let document = DocumentSnapshot::borrowed(&self.path, &snapshot.docs()[&self.key.path_key]);
        if stage == DiagnosticStage::Stage2 {
            return analyze(&mut snapshot, &document, self.key, Some(cancelled), stages)
                .map(DiagnosticAnalysis::Report);
        }

        let delivered = self.delivered.filter(|_| !self.key.partial);
        let retention = delivered
            .as_ref()
            .and_then(|previous| previous.retention(&self.key, document.indexed()));
        if delivered.is_some() && retention.is_none() {
            return Ok(DiagnosticAnalysis::Unavailable(
                PreviewUnavailable::LargeFileRetentionBudget,
            ));
        }
        let dirty = retention
            .as_ref()
            .and_then(|previous| previous.dirty_range());
        let mut verify = retention
            .as_ref()
            .map(|previous| previous.unresolved_to_verify(cancelled))
            .transpose()?
            .unwrap_or_default();
        let report = analyze_stage1(
            &mut snapshot,
            &document,
            self.key,
            dirty,
            &mut verify,
            Some(cancelled),
            stages,
        )?;
        match retention {
            Some(previous) => previous.merge(report, verify, cancelled),
            None => Ok(DiagnosticAnalysis::Report(report)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering::Relaxed;
    use std::thread;
    use std::time::{Duration, Instant};

    use lsp_types::{
        CodeActionContext, CodeActionKind, CompletionResponse, Documentation, FileChangeType,
        Position, Range, TextDocumentContentChangeEvent,
    };
    use serde_json::json;

    use super::*;
    use crate::protocol::path_uri;
    use crate::semantic::completion::CompletionClientCapabilities;
    use crate::semantic::diagnostics::{ContextCompleteness, DiagnosticCode, DiagnosticFixData};
    use crate::semantic::shared_disk::CacheEvent;
    use crate::semantic::{DefinitionKind, QueryProgress, SemanticTask};
    use crate::test_support::TestProject;

    fn run(engine: &mut Engine, path: &Path, stage: DiagnosticStage) -> Option<DiagnosticReport> {
        let key = engine.diagnostic_key(path).unwrap();
        engine
            .capture_diagnostics(path, key)
            .analyze_at_stage(stage, &AtomicBool::new(false))
            .unwrap()
    }

    fn unavailable_preview(engine: &mut Engine, path: &Path) -> PreviewUnavailable {
        let key = engine.diagnostic_key(path).unwrap();
        let mut reason = None;
        let report = engine
            .capture_diagnostics(path, key)
            .analyze_with_stages(
                DiagnosticStage::Stage1,
                &AtomicBool::new(false),
                &mut None,
                &mut reason,
            )
            .unwrap();
        assert!(report.is_none());
        reason.unwrap()
    }

    fn edit(engine: &mut Engine, path: &Path, version: i32, text: &str) {
        engine
            .edit(
                path,
                &[TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.into(),
                }],
                version,
            )
            .unwrap();
    }

    fn file(engine: &mut Engine, path: &Path, text: &str) {
        engine.open(path.into(), text.into(), 1).unwrap();
    }

    fn deliver(engine: &mut Engine, path: &Path) -> DiagnosticReport {
        let report = run(engine, path, DiagnosticStage::Stage2).unwrap();
        engine.install_diagnostic_report(report.clone());
        engine.mark_diagnostic_report_delivered(&report.snapshot);
        report
    }

    #[test]
    fn diagnostics_definition_and_completion_share_a_tree_free_disk_revision() {
        let project = TestProject::new();
        let text = "package sample\nfunc use(){ Shared() }\n";
        let sibling_text = "package sample\r\n// Disk documentation.\r\nfunc Shared() { var n int = \"🙂\"; _ = n }\r\n";
        let path = project.write("main.go", text);
        let sibling = project.write("sibling.go", sibling_text);
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["main.go", "sibling.go"], false)
        ));
        file(&mut engine, &path, text);
        let position = Position::new(1, 14);
        let definition = |engine: &mut Engine| {
            let QueryProgress::Ready(target) = engine
                .definition(&path, position, DefinitionKind::Declaration)
                .unwrap()
            else {
                panic!("workspace should be ready for definition");
            };
            target
        };
        let completion = |engine: &mut Engine| {
            let response = match engine
                .complete(
                    &path,
                    position,
                    None,
                    &CompletionClientCapabilities::default(),
                )
                .unwrap()
            {
                QueryProgress::Ready(response) => response,
                QueryProgress::Searching(mut task) => {
                    while !task.advance(engine).unwrap() {}
                    task.finish()
                }
                QueryProgress::Pending(_) => panic!("workspace should be ready for completion"),
            };
            let CompletionResponse::Array(items) = response else {
                panic!("expected complete candidates");
            };
            items.into_iter().find(|item| item.label == "Shared")
        };
        let disk_target = (
            sibling.clone(),
            Range::new(Position::new(2, 5), Position::new(2, 11)),
        );

        engine.state.shared_disk.clear_full_cache();
        let report = run(&mut engine, &path, DiagnosticStage::Stage2).unwrap();
        assert!(report.items.is_empty(), "{:?}", report.items);
        assert_eq!(definition(&mut engine), Some(disk_target.clone()));
        let item = completion(&mut engine).unwrap();
        assert_eq!(item.detail.as_deref(), Some("func Shared()"));
        assert!(
            matches!(item.documentation, Some(Documentation::MarkupContent(doc)) if doc.value == "Disk documentation.")
        );
        assert_eq!(engine.state.shared_disk.projection_counts(&sibling), (0, 1));

        engine.state.shared_disk.clear_full_cache();
        let warm = run(&mut engine, &path, DiagnosticStage::Stage1).unwrap();
        assert_eq!(warm.context_completeness, ContextCompleteness::Complete);
        assert!(warm.items.is_empty(), "{:?}", warm.items);

        file(
            &mut engine,
            &sibling,
            "package sample\nfunc OverlayOnly() {}\n",
        );
        assert!(definition(&mut engine).is_none());
        assert!(completion(&mut engine).is_none());
        assert!(
            run(&mut engine, &path, DiagnosticStage::Stage2)
                .unwrap()
                .items
                .iter()
                .any(|item| item.code == DiagnosticCode::NameUnresolved)
        );
        engine.close(&sibling);
        assert_eq!(definition(&mut engine), Some(disk_target.clone()));
        assert_eq!(engine.state.shared_disk.projection_counts(&sibling), (0, 1));

        project.write(
            "sibling.go",
            &sibling_text.replace("Disk documentation.", "Revised disk documentation."),
        );
        engine.file_changed(&sibling, FileChangeType::CHANGED);
        let item = completion(&mut engine).unwrap();
        assert!(
            matches!(item.documentation, Some(Documentation::MarkupContent(doc)) if doc.value == "Revised disk documentation.")
        );
        assert_eq!(engine.state.shared_disk.projection_counts(&sibling), (0, 2));

        // Selecting the sibling as the diagnostic target requires its function body.
        let sibling_report = run(&mut engine, &sibling, DiagnosticStage::Stage2).unwrap();
        assert!(
            sibling_report
                .items
                .iter()
                .any(|item| item.code == DiagnosticCode::TypeMismatch)
        );
        assert_eq!(engine.state.shared_disk.projection_counts(&sibling), (1, 2));

        engine.state.shared_disk.clear_full_cache();
        assert_eq!(definition(&mut engine), Some(disk_target));
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["main.go"], false)
        ));
        assert!(definition(&mut engine).is_none());
        assert!(completion(&mut engine).is_none());
        assert!(
            run(&mut engine, &path, DiagnosticStage::Stage2)
                .unwrap()
                .items
                .iter()
                .any(|item| item.code == DiagnosticCode::NameUnresolved)
        );
        assert_eq!(engine.state.shared_disk.projection_counts(&sibling), (1, 2));
    }

    #[test]
    fn diagnostic_worker_reads_an_imported_package_without_its_function_bodies() {
        let project = TestProject::new();
        let text = "package sample\nimport \"dep\"\nvar _ int = dep.Shared()\n";
        let path = project.write("main.go", text);
        let dependency = project.write(
            "dep/source.go",
            "package dep\nfunc Shared() int { value := 7; return value }\n",
        );
        let listing = format!(
            "{}{}",
            json!({"Dir":project.root,"ImportPath":"sample","Name":"sample","GoFiles":["main.go"],"Imports":["dep"]}),
            json!({"Dir":dependency.parent().unwrap(),"ImportPath":"dep","Name":"dep","GoFiles":["source.go"]}),
        );
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, false),
        ));
        file(&mut engine, &path, text);
        let report = run(&mut engine, &path, DiagnosticStage::Stage2).unwrap();
        assert!(report.items.is_empty(), "{:?}", report.items);
        assert_eq!(
            engine.state.shared_disk.projection_counts(&dependency),
            (0, 1)
        );
    }

    #[test]
    fn stage2_reuses_overlay_outlines_and_reports_current_utf16_ranges() {
        let project = TestProject::new();
        let first_text = "package sample\r\nvar Duplicate int\r\ntype Owner struct { Move int }\r\nfunc use() { Moved() }\r\n";
        let before = "package sample\r\nfunc body() {}\r\n/*🙂*/ var Duplicate int\r\nfunc (Owner) Move() {}\r\n/*🙂*/ func Moved() {}\r\n";
        let after = before
            .replace("func body() {}", "func body() {\r\n    _ = \"🙂\"\r\n}")
            .replace("/*🙂*/", "/*🙂🙂*/");
        let first = project.write("a.go", first_text);
        let path = project.write("b.go", before);
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["a.go", "b.go"], false),
        ));
        file(&mut engine, &first, first_text);
        file(&mut engine, &path, before);

        let cached = |engine: &Engine, file: &Path| {
            engine.state.documents[&path_key(file)]
                .cached_overlay_declarations()
                .cloned()
        };
        let redeclarations = |engine: &mut Engine| {
            let report = run(engine, &path, DiagnosticStage::Stage2).unwrap();
            assert_eq!(report.items.len(), 2, "{:?}", report.items);
            report
                .items
                .into_iter()
                .map(|item| {
                    assert_eq!(item.code, DiagnosticCode::NameRedeclared);
                    (item.message, item.range)
                })
                .collect::<HashMap<_, _>>()
        };
        let definition = |engine: &mut Engine| {
            let QueryProgress::Ready(Some((target, range))) = engine
                .definition(&first, Position::new(3, 14), DefinitionKind::Declaration)
                .unwrap()
            else {
                panic!("expected the definition of Moved");
            };
            assert_eq!(target, path);
            range
        };
        assert!(cached(&engine, &first).is_none());
        assert!(cached(&engine, &path).is_none());
        let declaration_revision = engine.state.documents[&path_key(&path)].declaration_revision;
        let original = redeclarations(&mut engine);
        let sibling = cached(&engine, &first).unwrap();
        let target = cached(&engine, &path).unwrap();
        assert_eq!(original, redeclarations(&mut engine));
        assert!(Arc::ptr_eq(&sibling, &cached(&engine, &first).unwrap()));
        assert!(Arc::ptr_eq(&target, &cached(&engine, &path).unwrap()));
        assert_eq!(
            original["Duplicate redeclared in this package"],
            Range::new(Position::new(2, 11), Position::new(2, 20)),
        );
        assert_eq!(
            definition(&mut engine),
            Range::new(Position::new(4, 12), Position::new(4, 17)),
        );

        edit(&mut engine, &path, 2, &after);
        assert!(cached(&engine, &path).is_none());
        assert_eq!(
            engine.state.documents[&path_key(&path)].declaration_revision,
            declaration_revision,
        );
        let moved = redeclarations(&mut engine);
        assert!(Arc::ptr_eq(&sibling, &cached(&engine, &first).unwrap()));
        assert!(!Arc::ptr_eq(&target, &cached(&engine, &path).unwrap()));
        assert_eq!(
            moved["Duplicate redeclared in this package"],
            Range::new(Position::new(4, 13), Position::new(4, 22)),
        );
        assert_eq!(
            moved["Move redeclared in this package"],
            Range::new(Position::new(5, 13), Position::new(5, 17)),
        );
        assert_eq!(
            definition(&mut engine),
            Range::new(Position::new(6, 14), Position::new(6, 19)),
        );
    }

    #[test]
    fn diagnostic_worker_discards_a_changed_disk_target_revision() {
        let project = TestProject::new();
        let path = project.write("main.go", "package sample\nvar old int\n");
        let mut engine = Engine::new(project.root.clone());
        let key = engine.diagnostic_key(&path).unwrap();
        let preview = engine.capture_diagnostics(&path, key.clone());
        let input = engine.capture_diagnostics(&path, key);

        project.write("main.go", "package sample\nvar successor string\n");
        assert!(input.analyze(&AtomicBool::new(false)).unwrap().is_none());
        let mut reason = None;
        assert!(
            preview
                .analyze_with_stages(
                    DiagnosticStage::Stage1,
                    &AtomicBool::new(false),
                    &mut None,
                    &mut reason,
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(reason, Some(PreviewUnavailable::DiskRevisionChanged));
    }

    #[test]
    fn stages_keep_unchanged_findings_after_utf16_remapping() {
        let project = TestProject::new();
        let before = "package sample\r\nfunc edit(){ _ = 1 }\r\nfunc stable(){ _ = \"🙂\"; var n int = \"bad\"; _ = n }\r\n";
        let after = before.replace("_ = 1", "\r\n_ = unknown");
        let path = project.write("sample.go", before);
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["sample.go"], false)
        ));
        file(&mut engine, &path, before);
        let previous = deliver(&mut engine, &path);
        let previous_type = previous
            .items
            .iter()
            .find(|item| item.code == DiagnosticCode::TypeMismatch)
            .unwrap();
        edit(&mut engine, &path, 2, &after);

        let first = run(&mut engine, &path, DiagnosticStage::Stage1).unwrap();
        assert!(
            first
                .items
                .iter()
                .any(|item| item.code == DiagnosticCode::NameUnresolved)
        );
        let moved = first
            .items
            .iter()
            .find(|item| item.code == DiagnosticCode::TypeMismatch)
            .unwrap();
        assert_eq!(
            moved.range.start,
            Position::new(
                previous_type.range.start.line + 1,
                previous_type.range.start.character
            )
        );
        let second = run(&mut engine, &path, DiagnosticStage::Stage2).unwrap();
        assert!(second.same_visible_content(&first));
    }

    #[test]
    fn locally_resolved_missing_name_is_cleared_in_the_fast_report() {
        let project = TestProject::new();
        let before = "package sample\nfunc f(){ _ = missing }\n";
        let after = "package sample\nfunc f(){ missing := 1; _ = missing }\n";
        let path = project.write("sample.go", before);
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["sample.go"], false)
        ));
        file(&mut engine, &path, before);
        let previous = deliver(&mut engine, &path);
        assert_eq!(previous.items[0].code, DiagnosticCode::NameUnresolved);
        edit(&mut engine, &path, 2, after);

        let first = run(&mut engine, &path, DiagnosticStage::Stage1).unwrap();
        assert!(first.items.is_empty(), "{:?}", first.items);
    }

    #[test]
    fn stage_one_rechecks_positioned_package_errors_after_a_syntax_repair() {
        let project = TestProject::new();
        let before = "package sample\nfunc stable(){ _ = 1 }\nfunc edited(){ _ = ) }\n";
        let path = project.write("sample.go", before);
        let listing = serde_json::json!({
            "Dir": project.root, "ImportPath": "sample", "Name": "sample", "GoFiles": ["sample.go"],
            "Error": {"Err": "expected operand, found ')'", "Pos": "sample.go:2:20"}
        });
        let graph = Workspace::from_test_listing(
            std::slice::from_ref(&project.root),
            &listing.to_string(),
            false,
        );
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(engine.workspace_load(), graph));
        file(&mut engine, &path, before);
        assert!(
            deliver(&mut engine, &path)
                .items
                .iter()
                .any(|item| item.code == DiagnosticCode::PackageLoad)
        );

        edit(&mut engine, &path, 2, &before.replace("= )", "= 2"));
        let first = run(&mut engine, &path, DiagnosticStage::Stage1).unwrap();
        assert!(first.items.is_empty(), "{:?}", first.items);

        edit(&mut engine, &path, 3, &before.replace("= )", "= @"));
        let first = run(&mut engine, &path, DiagnosticStage::Stage1).unwrap();
        assert!(
            first
                .items
                .iter()
                .any(|item| item.code == DiagnosticCode::SyntaxError)
        );
        assert!(
            first
                .items
                .iter()
                .all(|item| item.code != DiagnosticCode::PackageLoad),
            "{:?}",
            first.items
        );
    }

    #[test]
    fn stages_defer_if_the_edited_function_could_still_have_an_earlier_type_error() {
        let project = TestProject::new();
        let before = "package sample\nfunc f(){ var n int = \"bad\"; _ = n; _ = 1 }\n";
        let after = before.replace("_ = 1", "_ = unknown");
        let path = project.write("sample.go", before);
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["sample.go"], false)
        ));
        file(&mut engine, &path, before);
        let previous = deliver(&mut engine, &path);
        assert!(
            previous
                .items
                .iter()
                .any(|item| item.code == DiagnosticCode::TypeMismatch)
        );
        edit(&mut engine, &path, 2, &after);

        assert_eq!(
            unavailable_preview(&mut engine, &path),
            PreviewUnavailable::RetentionMergeFailed
        );
        let second = run(&mut engine, &path, DiagnosticStage::Stage2).unwrap();
        assert!(
            second
                .items
                .iter()
                .any(|item| item.code == DiagnosticCode::TypeMismatch)
        );
        assert!(
            second
                .items
                .iter()
                .any(|item| item.code == DiagnosticCode::NameUnresolved)
        );
    }

    #[test]
    fn same_lsp_version_with_new_dependency_meaning_defers_unsafe_retention() {
        let project = TestProject::new();
        let text = "package sample\nvar value int\n";
        let dependency_text = "package sample\nvar value int\n";
        let path = project.write("sample.go", text);
        let dependency = project.write("dependency.go", dependency_text);
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["sample.go", "dependency.go"], false)
        ));
        file(&mut engine, &path, text);
        file(&mut engine, &dependency, dependency_text);
        let previous = deliver(&mut engine, &path);
        assert!(
            previous
                .items
                .iter()
                .any(|item| item.code == DiagnosticCode::NameRedeclared)
        );
        edit(
            &mut engine,
            &dependency,
            2,
            "package sample\nvar other int\n",
        );

        let current = engine.diagnostic_key(&path).unwrap();
        assert!(previous.snapshot.same_document(&current));
        assert_ne!(previous.snapshot, current);
        assert_eq!(
            unavailable_preview(&mut engine, &path),
            PreviewUnavailable::RetainedDependenciesChanged
        );
        assert!(
            run(&mut engine, &path, DiagnosticStage::Stage2)
                .unwrap()
                .items
                .is_empty()
        );
    }

    #[test]
    fn large_visible_report_exceeds_the_preview_source_budget() {
        let project = TestProject::new();
        let text = format!(
            "package sample\nvar n int = \"bad\"\n// {}\n",
            "x".repeat(1024 * 1024),
        );
        let path = project.write("sample.go", &text);
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["sample.go"], false)
        ));
        file(&mut engine, &path, &text);
        let parsed = engine
            .open_parse_wake()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert_eq!(
            engine.complete_open_parse(parsed).unwrap(),
            Some(path.clone())
        );
        assert!(!deliver(&mut engine, &path).items.is_empty());
        edit(&mut engine, &path, 2, &text.replace("\"bad\"", "1"));
        assert_eq!(
            unavailable_preview(&mut engine, &path),
            PreviewUnavailable::LargeFileRetentionBudget
        );
        assert!(
            run(&mut engine, &path, DiagnosticStage::Stage2)
                .unwrap()
                .items
                .is_empty()
        );
    }

    #[test]
    fn code_actions_wait_for_complete_fix_data_and_equivalent_promotion_keeps_id() {
        let project = TestProject::new();
        let text = "package sample\nfunc f(){ unused := 1 }\n";
        let path = project.write("sample.go", text);
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["sample.go"], false)
        ));
        file(&mut engine, &path, text);
        let second = run(&mut engine, &path, DiagnosticStage::Stage2).unwrap();
        let key = second.snapshot.clone();
        let item = second
            .items
            .iter()
            .find(|item| item.code == DiagnosticCode::VarUnused)
            .unwrap();
        let uri = path_uri(&path).unwrap();
        let range = item.range;
        let only = [CodeActionKind::QUICKFIX];
        let mut carried = item.clone();
        carried.fix_data = DiagnosticFixData::None;
        let first = DiagnosticReport::at_stage(
            key.clone(),
            vec![carried],
            DiagnosticStage::Stage1,
            ContextCompleteness::Complete,
        );
        let id = first.result_id.clone();
        engine.install_diagnostic_report(first.clone());
        assert!(
            engine
                .code_actions_for_diagnostic_key(&path, &uri, range, Some(&only), &key)
                .unwrap()
                .is_empty()
        );

        engine.install_diagnostic_report(second);
        engine.install_diagnostic_report(first);
        let promoted = engine.diagnostic_report_for_key(&key).unwrap();
        assert_eq!(promoted.result_id, id);
        assert_eq!(promoted.diagnostic_stage, DiagnosticStage::Stage2);
        assert_eq!(
            engine
                .code_actions_for_diagnostic_key(&path, &uri, range, Some(&only), &key)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn delivered_code_action_data_survives_report_eviction_only_for_its_snapshot() {
        let project = TestProject::new();
        let before = "package sample\nfunc f(){ unused := 1 }\n";
        let path = project.write("sample.go", before);
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["sample.go"], false)
        ));
        file(&mut engine, &path, before);
        let report = deliver(&mut engine, &path);
        let unused = report
            .items
            .iter()
            .find(|item| item.code == DiagnosticCode::VarUnused)
            .unwrap();
        let uri = path_uri(&path).unwrap();
        let context = CodeActionContext {
            diagnostics: Vec::new(),
            only: Some(vec![CodeActionKind::QUICKFIX]),
            trigger_kind: None,
        };
        engine
            .diagnostics_cache
            .invalidate_reports(&report.snapshot.path_key);
        assert!(engine.diagnostic_report_for_key(&report.snapshot).is_none());
        let actions = engine
            .local_code_actions(&path, &uri, unused.range, &context)
            .unwrap()
            .unwrap();
        assert_eq!(actions.len(), 1);

        let after = "package sample\nfunc f(){ unused := 1; _ = unused }\n";
        edit(&mut engine, &path, 2, after);
        assert!(
            engine
                .local_code_actions(&path, &uri, unused.range, &context)
                .unwrap()
                .is_none()
        );
        engine.close(&path);
        file(&mut engine, &path, before);
        assert!(
            engine
                .local_code_actions(&path, &uri, unused.range, &context)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn workspace_fallback_is_a_partial_stage_one_report_and_reopen_changes_the_key() {
        let project = TestProject::new();
        let text = "package sample\nfunc f(){ _ = ) }\n";
        let path = project.write("sample.go", text);
        let mut engine = Engine::new(project.root.clone());
        file(&mut engine, &path, text);
        let fallback = deliver(&mut engine, &path);
        assert_eq!(fallback.context_completeness, ContextCompleteness::Partial);
        assert_eq!(fallback.diagnostic_stage, DiagnosticStage::Stage1);
        assert!(
            fallback
                .items
                .iter()
                .any(|item| item.code == DiagnosticCode::SyntaxError)
        );
        engine.close(&path);
        file(&mut engine, &path, text);

        let reopened = engine.diagnostic_key(&path).unwrap();
        assert_eq!(reopened.version, fallback.snapshot.version);
        assert_ne!(
            reopened.open_generation(),
            fallback.snapshot.open_generation()
        );
        assert!(!reopened.same_document(&fallback.snapshot));
        assert!(
            engine
                .diagnostics_cache
                .delivered(&reopened.path_key)
                .is_none()
        );
    }

    #[test]
    fn close_releases_the_delivered_preview_while_captured_diagnostics_keep_their_snapshot() {
        let project = TestProject::new();
        let before = "package sample\nfunc f(){ _ = missing }\n";
        let path = project.write("sample.go", before);
        let mut engine = Engine::new(project.root.clone());
        file(&mut engine, &path, before);
        let visible = deliver(&mut engine, &path);
        let key = path_key(&path);
        let old_text = Arc::downgrade(&engine.state.documents[&key].text);

        edit(&mut engine, &path, 2, "package sample\nfunc f() {}\n");
        assert!(old_text.upgrade().is_some());
        let current = engine.diagnostic_key(&path).unwrap();
        let captured = engine.capture_diagnostics(&path, current);
        engine.close(&path);
        assert!(!engine.diagnostics_cache.has_reports_for(&key));
        assert!(old_text.upgrade().is_some());

        file(&mut engine, &path, before);
        engine.mark_diagnostic_report_delivered(&visible.snapshot);
        assert!(engine.diagnostics_cache.delivered(&key).is_none());
        drop(captured);
        assert!(old_text.upgrade().is_none());
    }

    #[test]
    fn cancelling_shared_read_and_parse_waits_releases_both_subscribers() {
        for (flight, waiting) in [
            (CacheEvent::Read, CacheEvent::WaitRead),
            (CacheEvent::Parse, CacheEvent::WaitParse),
            (CacheEvent::Declarations, CacheEvent::WaitDeclarations),
        ] {
            let project = TestProject::new();
            let text = "package sample\nvar v int\n";
            let path = project.write("sample.go", text);
            let mut engine = Engine::new(project.root.clone());
            let observed = if flight == CacheEvent::Declarations {
                let sibling = project.write("sibling.go", "package sample\nfunc F() {}\n");
                assert!(engine.install_workspace(
                    engine.workspace_load(),
                    project.workspace(&["sample.go", "sibling.go"], false),
                ));
                file(&mut engine, &path, text);
                sibling
            } else {
                path.clone()
            };
            let key = engine.diagnostic_key(&path).unwrap();
            let producer = engine.capture_diagnostics(&path, key.clone());
            let waiter = engine.capture_diagnostics(&path, key);
            let (started, start) = crossbeam_channel::bounded(1);
            let (subscribed, subscription) = crossbeam_channel::bounded(1);
            let (release, blocked) = crossbeam_channel::bounded(1);
            let (exited, exit) = crossbeam_channel::bounded(1);
            let (producer_done, producer_exit) = crossbeam_channel::bounded(1);
            engine
                .state
                .shared_disk
                .set_hook(Some(Arc::new(move |_, event| {
                    if event == flight {
                        started.send(()).unwrap();
                        blocked.recv().ok();
                    } else if event == waiting {
                        subscribed.send(()).unwrap();
                    }
                })));
            let producer_cancel = AtomicBool::new(false);
            let waiter_cancel = AtomicBool::new(false);
            let (start, subscription, exit, producer_exit) = thread::scope(|scope| {
                let producer_flag = &producer_cancel;
                scope.spawn(move || {
                    producer_done.send(producer.analyze(producer_flag)).unwrap();
                });
                let start = start.recv_timeout(Duration::from_secs(5));
                let waiter_flag = &waiter_cancel;
                scope.spawn(move || {
                    let result = waiter.analyze(waiter_flag);
                    exited.send((result, Instant::now())).unwrap();
                });
                let subscription = subscription.recv_timeout(Duration::from_secs(5));
                producer_cancel.store(true, Relaxed);
                let signaled_at = Instant::now();
                waiter_cancel.store(true, Relaxed);
                let exit = exit.recv_timeout(Duration::from_millis(250));
                let producer_exit = producer_exit.recv_timeout(Duration::from_millis(250));
                release.send(()).unwrap();
                (
                    start,
                    subscription,
                    exit.map(|(result, stopped_at)| {
                        (result, stopped_at.saturating_duration_since(signaled_at))
                    }),
                    producer_exit,
                )
            });
            start.unwrap();
            subscription.unwrap();
            let (result, delay) = exit.unwrap();
            assert!(result.unwrap().is_none());
            assert!(producer_exit.unwrap().unwrap().is_none());
            assert!(
                delay <= Duration::from_millis(50),
                "{flight:?} waiter stopped after {delay:?}"
            );
            engine.state.shared_disk.set_hook(None);
            let expected = if flight == CacheEvent::Read {
                (1, 0)
            } else {
                (1, 1)
            };
            assert_eq!(engine.state.shared_disk.counts(&observed), expected);
        }
    }
}
