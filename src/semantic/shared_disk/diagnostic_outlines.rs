use super::*;
use crate::symbols::{DiagnosticOutline, collect_diagnostic_outline};

const OUTLINE_ENTRIES: usize = 1024;
const OUTLINE_BYTES: usize = 16 * 1024 * 1024;

/// Retain bounded diagnostic data for an exact, already validated artifact.
/// The weak identity prevents address reuse and does not retain the artifact.
pub(super) struct DiagnosticProjectionCache<I, T>(Lru<usize, (Weak<I>, Arc<T>)>);

impl<I, T> DiagnosticProjectionCache<I, T> {
    pub(super) fn new(entries: usize, bytes: usize) -> Self {
        Self(Lru::new(entries, bytes))
    }

    pub(super) fn get(&mut self, identity: &Arc<I>) -> Option<Arc<T>> {
        self.0
            .get(&(Arc::as_ptr(identity) as usize))
            .map(|(_, value)| Arc::clone(value))
    }

    pub(super) fn insert(
        &mut self,
        identity: &Arc<I>,
        value: Arc<T>,
        heap: usize,
    ) -> Retired<usize, (Weak<I>, Arc<T>)> {
        let key = Arc::as_ptr(identity) as usize;
        let weight =
            heap + size_of::<T>() + size_of::<(usize, Weak<I>, Arc<T>)>() + 2 * size_of::<usize>();
        self.0
            .insert_untracked(key, (Arc::downgrade(identity), value), weight)
    }
}

pub(super) type DiagnosticOutlineCache =
    DiagnosticProjectionCache<SharedDeclarations, DiagnosticOutline>;

impl Default for DiagnosticOutlineCache {
    fn default() -> Self {
        Self::new(OUTLINE_ENTRIES, OUTLINE_BYTES)
    }
}

impl SharedDiskCache {
    pub(in crate::semantic) fn cached_diagnostic_outline(
        &self,
        core: &Arc<SharedDeclarations>,
    ) -> Option<Arc<DiagnosticOutline>> {
        self.diagnostic_outlines.lock().unwrap().get(core)
    }

    pub(super) fn remember_diagnostic_outline(
        &self,
        core: &Arc<SharedDeclarations>,
        outline: DiagnosticOutline,
    ) -> Arc<DiagnosticOutline> {
        let weight = outline.heap_weight();
        let outline = Arc::new(outline);
        let retired =
            self.diagnostic_outlines
                .lock()
                .unwrap()
                .insert(core, Arc::clone(&outline), weight);
        drop(retired);
        outline
    }

    pub(in crate::semantic) fn indexed_diagnostic_outline(
        &self,
        core: &Arc<SharedDeclarations>,
        source: &IndexedSource,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Arc<DiagnosticOutline>> {
        if let Some(outline) = self.cached_diagnostic_outline(core) {
            return Ok(outline);
        }
        let outline = collect_diagnostic_outline(&source.tree, &source.text, cancelled)?;
        Ok(self.remember_diagnostic_outline(core, outline))
    }

    pub(in crate::semantic) fn disk_diagnostic_outline(
        &self,
        core: &Arc<SharedDeclarations>,
        parser: &mut Parser,
        path: &Path,
        text: &NavigationText,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Arc<DiagnosticOutline>> {
        if let Some(outline) = self.cached_diagnostic_outline(core) {
            return Ok(outline);
        }
        let outline = self.project_disk_diagnostic_outline(parser, path, text, cancelled)?;
        Ok(self.remember_diagnostic_outline(core, outline))
    }

    pub(super) fn project_disk_diagnostic_outline(
        &self,
        parser: &mut Parser,
        path: &Path,
        text: &NavigationText,
        cancelled: Option<&AtomicBool>,
    ) -> Result<DiagnosticOutline> {
        let source = if let Some(revision) = self.cached_parse(path, text) {
            revision.into_indexed()
        } else {
            diagnostic_cold_parse(path);
            self.parse_presentation_syntax(
                parser,
                path,
                text.text.clone(),
                cancelled.unwrap_or(&SHARED_LOAD),
            )?
            .0
        };
        collect_diagnostic_outline(&source.tree, &source.text, cancelled)
    }
}
