//! Temporary type evidence for one verified dependency revision. It is never
//! installed in package indexes or in the resolver's shared declaration caches.
use super::*;
use crate::semantic::{index::IndexReader, resolver::is_predeclared_type};
use crate::workspace::Package;
use std::path::PathBuf;

#[derive(Debug)]
pub(in crate::semantic) struct Unproven(pub(in crate::semantic) &'static str);

impl std::fmt::Display for Unproven {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Unproven {}

impl Unproven {
    pub(in crate::semantic::completion) fn route(&self) -> Route {
        match self.0 {
            "initializer_call"
            | "nonlocal_value_call"
            | "nonlocal_value_reference"
            | "untyped_value_init" => Route::Inference,
            _ => Route::ComplexType,
        }
    }
}

pub(in crate::semantic) struct SliceTypes {
    file: ExportFile,
    path: PathBuf,
    package: String,
    // A negative entry is only created after excluding shadowing in siblings.
    known: HashMap<String, Option<TypeDetails>>,
    parameters: Vec<String>,
}

impl SliceTypes {
    pub(in crate::semantic::completion) fn new(
        file: &ExportFile,
        path: &Path,
        package: &Package,
    ) -> Self {
        Self {
            file: file.clone(),
            path: path.to_owned(),
            package: package.id().to_owned(),
            known: HashMap::new(),
            parameters: Vec::new(),
        }
    }

    pub(in crate::semantic) fn imports(&self, file: &Path) -> Result<&[Import]> {
        if self.path != file {
            return Err(Unproven("external_type_origin").into());
        }
        Ok(&self.file.locator.imports)
    }

    // Match package lookup order without entering the full declaration cache
    // for the sliced file. Real calls still need generic inference. Return
    // the operand's own syntax for a single locally resolvable reference.
    pub(in crate::semantic) fn initializer_binding(
        &self,
        indexes: &mut IndexReader<'_>,
        package: &Package,
        name: &str,
        call: bool,
    ) -> Result<Option<(Symbol, Option<Rc<Source>>)>> {
        if package.id() != self.package {
            return Err(Unproven("nonlocal_value_reference").into());
        }
        let mut entry = self.file.locator.entries.get(name);
        if !is_exported(name) {
            for (i, spec) in self.file.locator.private_operands.iter().enumerate() {
                if i % 256 == 0 {
                    check_optional_cancelled(indexes.cancelled)?;
                }
                if &self.file.text[bytes(&spec.name)] == name && entry.replace(spec).is_some() {
                    return Err(Unproven("ambiguous_value_reference").into());
                }
            }
        }
        if entry.is_none() && !is_predeclared_type(name) && !matches!(name, "true" | "false") {
            return Err(Unproven(if call {
                "nonlocal_value_call"
            } else {
                "nonlocal_value_reference"
            })
            .into());
        }
        let project = indexes.workspace.is_project_package(package);
        let mut found = false;
        for path in indexes.files(package).iter() {
            check_optional_cancelled(indexes.cancelled)?;
            if path == self.path {
                found = true;
                if let Some(spec) = entry {
                    if call && spec.kind != Decl::Type {
                        return Err(Unproven("initializer_call").into());
                    }
                    let export = self
                        .file
                        .get_spec(indexes.parser, &self.path, name, spec, indexes.cancelled)?
                        .map_err(|_| Unproven("value_type_unresolved"))?;
                    if export.initializer.is_some()
                        || matches!(export.symbol.kind, SymbolKind::Value(_) | SymbolKind::Type)
                    {
                        return Ok(Some((export.symbol, export.initializer)));
                    }
                    return Err(Unproven("untyped_value_init").into());
                }
            } else if indexes
                .filtered_index(path, project, |names| names.may_declare(name))?
                .is_some_and(|index| index.symbols.declaration(name).is_some())
            {
                return Err(Unproven("nonlocal_value_reference").into());
            }
        }
        if !found {
            return Err(Unproven("nonlocal_value_reference").into());
        }
        Ok(None)
    }

    fn check_precedence(
        &self,
        indexes: &mut IndexReader<'_>,
        package: &Package,
        name: &str,
    ) -> Result<()> {
        let project = indexes.workspace.is_project_package(package);
        for path in indexes.files(package).iter() {
            check_optional_cancelled(indexes.cancelled)?;
            if path == self.path {
                return Ok(());
            }
            if indexes
                .filtered_index(path, project, |names| names.may_declare_type(name))?
                .is_some_and(|index| index.symbols.type_details(name).is_some())
            {
                return Err(Unproven("earlier_type_declaration").into());
            }
        }
        Err(Unproven("nonlocal_type_identity").into())
    }

    pub(in crate::semantic::completion) fn begin(
        &mut self,
        indexes: &mut IndexReader<'_>,
        package: &Package,
        name: &str,
        export: &CompletionExport,
    ) -> Result<()> {
        self.parameters.clear();
        let parameters = if let Some(details) = &export.details {
            if !self.known.contains_key(name) {
                self.check_precedence(indexes, package, name)?;
                self.known.insert(name.to_owned(), Some(details.clone()));
            }
            &details.parameters
        } else if let SymbolKind::Function(signature) = &export.symbol.kind {
            &signature.type_parameters
        } else {
            return Ok(());
        };
        self.parameters
            .extend(parameters.iter().map(|p| p.name.clone()));
        Ok(())
    }

    pub(in crate::semantic) fn lookup(
        &mut self,
        indexes: &mut IndexReader<'_>,
        package: &Package,
        name: &str,
    ) -> Result<Option<(PathBuf, TypeDetails)>> {
        check_optional_cancelled(indexes.cancelled)?;
        if package.id() != self.package {
            return Err(Unproven("imported_type_identity").into());
        }
        // An uninstantiated generic head may mention its own parameters.
        // Never use their absence as evidence for a different declaration.
        let parameter = self.parameters.iter().any(|p| p == name);
        if let Some(found) = self.known.get(name) {
            return Ok(found.clone().map(|d| (self.path.clone(), d)));
        }
        let details = if self
            .file
            .locator
            .entries
            .get(name)
            .is_some_and(|s| s.kind == Decl::Type)
        {
            self.check_precedence(indexes, package, name)?;
            let export = self
                .file
                .get(indexes.parser, &self.path, name, indexes.cancelled)?
                .map_err(|_| Unproven("unreliable_type_slice"))?;
            Some(export.details.ok_or(Unproven("insufficient_type_head"))?)
        } else if is_predeclared_type(name) || parameter {
            // Do not assume a builtin from spelling alone. Check the current
            // graph including unsaved siblings, without indexing this file.
            let project = indexes.workspace.is_project_package(package);
            for sibling in indexes.files(package).iter() {
                check_optional_cancelled(indexes.cancelled)?;
                if sibling != self.path
                    && indexes
                        .filtered_index(sibling, project, |names| names.may_declare_type(name))?
                        .is_some_and(|index| index.symbols.type_details(name).is_some())
                {
                    return Err(Unproven(if parameter {
                        "nonlocal_type_identity"
                    } else {
                        "shadowed_builtin"
                    })
                    .into());
                }
            }
            if parameter {
                return Ok(None);
            }
            None
        } else {
            return Err(Unproven("nonlocal_type_identity").into());
        };
        self.known.insert(name.to_owned(), details.clone());
        Ok(details.map(|d| (self.path.clone(), d)))
    }
}
