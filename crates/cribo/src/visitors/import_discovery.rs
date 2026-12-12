//! Import discovery visitor that finds all imports in a Python module,
//! including those nested within functions, classes, and other scopes.
//! Also performs semantic analysis to determine import usage patterns.

use ruff_python_ast::{
    AnyNodeRef, Expr, ExprAttribute, ExprCall, ExprName, ExprUnaryOp, Stmt, StmtImport,
    StmtImportFrom, UnaryOp,
    visitor::source_order::{SourceOrderVisitor, TraversalSignal, walk_expr, walk_stmt},
};
use ruff_text_size::{Ranged, TextRange};

use crate::{
    resolver::ModuleId,
    symbol_conflict_resolver::SymbolConflictResolver,
    types::{FxIndexMap, FxIndexSet},
};

/// Execution context for code - determines when code runs relative to module import
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ExecutionContext {
    /// Code at module level - executes when module is imported
    ModuleLevel,
    /// Inside a function body - executes when function is called
    FunctionBody,
    /// Inside a class body - executes when class is defined (at module import time)
    ClassBody,
    /// Inside a class method - executes when method is called
    ClassMethod { is_init: bool },
    /// Type annotation context - may not execute at runtime
    TypeAnnotation,
}

/// Usage information for an imported name
#[derive(Debug, Clone)]
pub(super) struct ImportUsage {
    /// Where the name was used
    pub _location: TextRange,
    /// In what execution context
    pub _context: ExecutionContext,
    /// The actual name used (might be aliased)
    pub _name_used: String,
}

/// Type of import statement
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ImportType {
    /// import module
    Direct,
    /// from module import ...
    From,
    /// from . import ... (relative)
    Relative { level: u32 },
    /// `importlib.import_module("module`") with static string
    ImportlibStatic,
    /// `importlib.import_module("module")` whose remaining arguments cannot be
    /// safely discarded (e.g. a side-effectful `package=touch()` expression): the
    /// call stays a runtime import, so its literal target must stay installed and
    /// reach requirements generation instead of being bundled
    ImportlibPreserved,
}

/// An import discovered during AST traversal
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredImport {
    /// The module being imported
    pub module_name: Option<String>,
    /// Names being imported (for from imports)
    pub names: Vec<(String, Option<String>)>, // (name, alias)
    /// Location where the import was found
    pub location: ImportLocation,
    /// Source range of the import statement
    pub range: TextRange,
    /// Import level for relative imports
    pub level: u32,
    /// Type of import
    pub import_type: ImportType,
    /// Execution contexts where this import is used
    pub execution_contexts: FxIndexSet<ExecutionContext>,
    /// Whether this import is used in a class __init__ method
    pub is_used_in_init: bool,
    /// Whether this import can be moved to function scope
    pub is_movable: bool,
    /// Whether this import is only used within `TYPE_CHECKING` blocks
    pub is_type_checking_only: bool,
    /// Package context for relative `ImportlibStatic` imports (e.g., "package" in
    /// `importlib.import_module(".submodule`", "package"))
    pub package_context: Option<String>,
}

/// Where an import was discovered in the AST
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImportLocation {
    /// Import at module level
    Module,
    /// Import inside a function
    Function(String),
    /// Import inside a class definition
    Class(String),
    /// Import inside a method
    Method { class: String, method: String },
    /// Import inside a conditional block
    Conditional { depth: usize },
    /// Import inside other nested scope
    Nested(Vec<ScopeElement>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScopeElement {
    Function(String),
    Class(String),
    If,
    While,
    For,
    With,
    Try,
}

/// Visitor that discovers all imports in a Python module and analyzes their usage
pub(crate) struct ImportDiscoveryVisitor<'a> {
    /// All discovered imports
    imports: Vec<DiscoveredImport>,
    /// Current scope stack
    scope_stack: Vec<ScopeElement>,
    /// Stack of scope-local maps from imported names to their module sources
    imported_names_stack: Vec<FxIndexMap<String, String>>,
    /// Stack of scope-local names rebound by non-import bindings (function
    /// parameters, assignments, loop/with targets); parallel to
    /// `imported_names_stack` so shadowing can be resolved per scope
    shadowed_names_stack: Vec<FxIndexSet<String>>,
    /// Names rebound only inside conditional control flow (if/try/for/while
    /// branches) of each scope: the import binding REMAINS POSSIBLE at runtime,
    /// so calls through such names are recorded as preserved runtime imports
    /// instead of being ignored; parallel to `shadowed_names_stack`
    conditionally_shadowed_names_stack: Vec<FxIndexSet<String>>,
    /// Track usage of each imported name
    name_usage: FxIndexMap<String, Vec<ImportUsage>>,
    /// Optional reference to semantic bundler for enhanced analysis
    _semantic_bundler: Option<&'a SymbolConflictResolver>,
    /// Current module ID if available
    _module_id: Option<ModuleId>,
    /// Current execution context
    current_context: ExecutionContext,
    /// Stack to track `TYPE_CHECKING` state (for nested if blocks)
    type_checking_stack: Vec<bool>,
    /// Track if we have importlib imported
    has_importlib: bool,
}

impl Default for ImportDiscoveryVisitor<'_> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> ImportDiscoveryVisitor<'a> {
    /// Create a new import discovery visitor
    pub(crate) fn new() -> Self {
        log::debug!("Creating new ImportDiscoveryVisitor");
        Self {
            imports: Vec::new(),
            scope_stack: Vec::new(),
            imported_names_stack: vec![FxIndexMap::default()],
            shadowed_names_stack: vec![FxIndexSet::default()],
            conditionally_shadowed_names_stack: vec![FxIndexSet::default()],
            name_usage: FxIndexMap::default(),
            _semantic_bundler: None,
            _module_id: None,
            current_context: ExecutionContext::ModuleLevel,
            type_checking_stack: Vec::new(),
            has_importlib: false,
        }
    }

    /// Create a new visitor with conflict resolver for enhanced analysis
    pub(crate) fn with_conflict_resolver(
        conflict_resolver: &'a SymbolConflictResolver,
        module_id: ModuleId,
    ) -> Self {
        Self {
            imports: Vec::new(),
            scope_stack: Vec::new(),
            imported_names_stack: vec![FxIndexMap::default()],
            shadowed_names_stack: vec![FxIndexSet::default()],
            conditionally_shadowed_names_stack: vec![FxIndexSet::default()],
            name_usage: FxIndexMap::default(),
            _semantic_bundler: Some(conflict_resolver),
            _module_id: Some(module_id),
            current_context: ExecutionContext::ModuleLevel,
            type_checking_stack: Vec::new(),
            has_importlib: false,
        }
    }

    #[inline]
    fn insert_imported_name(&mut self, name: String, module_key: String) {
        // A live import binding replaces any pending body-wide shadow for the name
        // in this scope: usage AFTER the import statement resolves to it (source
        // order), while usage before it still sees the shadow (UnboundLocalError
        // semantics for function scopes)
        if let Some(top) = self.shadowed_names_stack.last_mut() {
            top.shift_remove(&name);
        }
        if let Some(top) = self.conditionally_shadowed_names_stack.last_mut() {
            top.shift_remove(&name);
        }
        if let Some(top) = self.imported_names_stack.last_mut() {
            top.insert(name, module_key);
        }
    }

    #[inline]
    fn lookup_imported_name(&self, name: &str) -> Option<&String> {
        for scope in self.imported_names_stack.iter().rev() {
            if let Some(v) = scope.get(name) {
                return Some(v);
            }
        }
        None
    }

    /// Install a function's binding scope: scope stack element, fresh
    /// scope-local import map, and the body-wide shadow set. Python scoping
    /// makes any name assigned in the function local for the WHOLE body, so a
    /// call before the assignment must not be attributed to an enclosing
    /// import either (it raises `UnboundLocalError` at runtime). This includes
    /// IMPORT bindings: `import json as importlib` later in the body makes
    /// earlier uses of `importlib` unbound too — the shadow is lifted when the
    /// import statement itself is reached (see `insert_imported_name`). Names
    /// declared `global` rebind the module scope instead of shadowing.
    fn enter_function_scope(&mut self, func: &ruff_python_ast::StmtFunctionDef) {
        self.scope_stack
            .push(ScopeElement::Function(func.name.to_string()));
        self.imported_names_stack.push(FxIndexMap::default());
        // Parameters rebind their names for the function body, shadowing any
        // same-named import from an enclosing scope
        let mut parameter_names = FxIndexSet::default();
        for param in func
            .parameters
            .posonlyargs
            .iter()
            .chain(&func.parameters.args)
            .chain(&func.parameters.kwonlyargs)
        {
            parameter_names.insert(param.parameter.name.as_str().to_owned());
        }
        if let Some(vararg) = &func.parameters.vararg {
            parameter_names.insert(vararg.name.as_str().to_owned());
        }
        if let Some(kwarg) = &func.parameters.kwarg {
            parameter_names.insert(kwarg.name.as_str().to_owned());
        }
        {
            let scope_globals = crate::visitors::collect_scope_global_declarations(&func.body);
            crate::visitors::LocalVarCollector::new(&mut parameter_names, &scope_globals)
                .collect_from_stmts(&func.body);
        }
        self.shadowed_names_stack.push(parameter_names);
        self.conditionally_shadowed_names_stack
            .push(FxIndexSet::default());
    }

    #[inline]
    fn insert_shadowed_name(&mut self, name: String) {
        // A rebinding inside conditional control flow (if/try/for/while branch)
        // may not execute: the import binding remains POSSIBLE, so the name is
        // recorded as conditionally shadowed instead of dead
        if self.in_conditional_context() {
            if let Some(top) = self.conditionally_shadowed_names_stack.last_mut() {
                top.insert(name);
            }
            return;
        }
        if let Some(top) = self.shadowed_names_stack.last_mut() {
            top.insert(name);
        }
    }

    /// Return whether the traversal is inside conditional control flow of the
    /// CURRENT binding scope: any if/try/for/while element after the innermost
    /// function or class scope. `with` bodies always execute and are not
    /// conditional.
    fn in_conditional_context(&self) -> bool {
        self.scope_stack
            .iter()
            .rev()
            .take_while(|element| {
                !matches!(element, ScopeElement::Function(_) | ScopeElement::Class(_))
            })
            .any(|element| {
                matches!(
                    element,
                    ScopeElement::If | ScopeElement::While | ScopeElement::For | ScopeElement::Try
                )
            })
    }

    /// Return whether a name's import binding is rebound ONLY inside conditional
    /// control flow: the binding remains possible at runtime, so calls through
    /// the name must be preserved verbatim with their targets kept importable.
    fn is_name_conditionally_shadowed(&self, name: &str) -> bool {
        for (conditionally_shadowed, imported) in self
            .conditionally_shadowed_names_stack
            .iter()
            .rev()
            .zip(self.imported_names_stack.iter().rev())
        {
            if conditionally_shadowed.contains(name) {
                return true;
            }
            if imported.contains_key(name) {
                return false;
            }
        }
        false
    }

    /// Return whether a non-import binding (function parameter, assignment, loop or
    /// with-statement target) rebinds a name before any import of it is reached when
    /// walking scopes innermost-first: such a name must not be treated as `importlib`
    /// or one of its aliases.
    fn is_name_shadowed(&self, name: &str) -> bool {
        for (shadowed, imported) in self
            .shadowed_names_stack
            .iter()
            .rev()
            .zip(self.imported_names_stack.iter().rev())
        {
            if shadowed.contains(name) {
                return true;
            }
            if imported.contains_key(name) {
                return false;
            }
        }
        false
    }

    /// Collect plain names bound by an assignment-like target expression (a name, or
    /// tuple/list destructuring with optional starred elements). Attribute and
    /// subscript targets do not rebind a plain name.
    fn collect_binding_names(target: &Expr, record: &mut impl FnMut(String)) {
        match target {
            Expr::Name(name) => record(name.id.as_str().to_owned()),
            Expr::Tuple(tuple) => {
                for element in &tuple.elts {
                    Self::collect_binding_names(element, record);
                }
            }
            Expr::List(list) => {
                for element in &list.elts {
                    Self::collect_binding_names(element, record);
                }
            }
            Expr::Starred(starred) => Self::collect_binding_names(&starred.value, record),
            _ => {}
        }
    }

    /// Get all discovered imports
    pub(crate) fn into_imports(mut self) -> Vec<DiscoveredImport> {
        // Post-process imports to determine movability based on usage
        for i in 0..self.imports.len() {
            let import = &self.imports[i];
            let is_movable = self.is_import_movable(import);
            self.imports[i].is_movable = is_movable;

            // An import is type-checking-only if it was imported in a TYPE_CHECKING block
            // AND is not used anywhere outside of TYPE_CHECKING blocks
            // We already set is_type_checking_only when the import was discovered
            // No need to update it here since we track usage contexts separately
        }
        self.imports
    }

    /// Get the current location based on scope stack
    fn current_location(&self) -> ImportLocation {
        if self.scope_stack.is_empty() {
            return ImportLocation::Module;
        }

        // Analyze the scope stack to determine location
        match &self.scope_stack[..] {
            [ScopeElement::Function(name)] => ImportLocation::Function(name.clone()),
            [ScopeElement::Class(name)] => ImportLocation::Class(name.clone()),
            [ScopeElement::Class(class), ScopeElement::Function(method)] => {
                ImportLocation::Method {
                    class: class.clone(),
                    method: method.clone(),
                }
            }
            _ => {
                // Check if we're in any conditional
                let conditional_depth = self
                    .scope_stack
                    .iter()
                    .filter(|s| {
                        matches!(
                            s,
                            ScopeElement::If | ScopeElement::While | ScopeElement::For
                        )
                    })
                    .count();

                if conditional_depth > 0 {
                    ImportLocation::Conditional {
                        depth: conditional_depth,
                    }
                } else {
                    ImportLocation::Nested(self.scope_stack.clone())
                }
            }
        }
    }

    /// Check if we're currently in a `TYPE_CHECKING` block
    fn in_type_checking(&self) -> bool {
        self.type_checking_stack.iter().any(|&v| v)
    }

    /// Get current execution context based on scope stack
    fn get_current_execution_context(&self) -> ExecutionContext {
        if self.in_type_checking() {
            return ExecutionContext::TypeAnnotation;
        }

        // Prefer innermost function scope when present.
        if let Some(last_fn_idx) = self
            .scope_stack
            .iter()
            .rposition(|s| matches!(s, ScopeElement::Function(_)))
        {
            // If the innermost function is the method itself (directly under a class)
            // and not a nested function, classify as ClassMethod. Otherwise FunctionBody.
            if last_fn_idx > 0
                && let (ScopeElement::Class(_), ScopeElement::Function(method_name)) = (
                    &self.scope_stack[last_fn_idx - 1],
                    &self.scope_stack[last_fn_idx],
                )
                && last_fn_idx == self.scope_stack.len() - 1
            {
                return ExecutionContext::ClassMethod {
                    is_init: method_name == crate::python::constants::INIT_STEM,
                };
            }
            return ExecutionContext::FunctionBody;
        }

        // No functions in scope; check for class body.
        if self
            .scope_stack
            .iter()
            .any(|s| matches!(s, ScopeElement::Class(_)))
        {
            return ExecutionContext::ClassBody;
        }

        self.current_context
    }

    /// Analyze whether an import can be moved to function scope
    fn is_import_movable(&self, import: &DiscoveredImport) -> bool {
        // Check if import has side effects
        if let Some(module_name) = &import.module_name
            && self.is_side_effect_import(module_name)
        {
            return false;
        }

        // Check execution contexts where import is used
        let requires_module_level = import.execution_contexts.iter().any(|ctx| match ctx {
            ExecutionContext::ModuleLevel | ExecutionContext::ClassBody => true,
            ExecutionContext::ClassMethod { is_init } => *is_init,
            ExecutionContext::FunctionBody | ExecutionContext::TypeAnnotation => false,
        });

        !requires_module_level && !import.is_used_in_init
    }

    /// Determine which branch of an if statement is `TYPE_CHECKING`
    /// Returns:
    /// - Some(true)  => `if TYPE_CHECKING:` (then-branch is type-checking)
    /// - Some(false) => `if not TYPE_CHECKING:` (else-branch is type-checking)
    /// - None        => not a `TYPE_CHECKING` guard
    fn type_checking_branch(expr: &Expr) -> Option<bool> {
        match expr {
            Expr::Name(name) if name.id.as_str() == "TYPE_CHECKING" => Some(true),
            Expr::Attribute(attr)
                if attr.attr.as_str() == "TYPE_CHECKING"
                    && matches!(&*attr.value, Expr::Name(n) if n.id.as_str() == "typing") =>
            {
                Some(true)
            }
            Expr::UnaryOp(ExprUnaryOp {
                op: UnaryOp::Not,
                operand,
                ..
            }) => {
                // Handle `if not TYPE_CHECKING:`
                match Self::type_checking_branch(operand) {
                    Some(true) => Some(false), // not TYPE_CHECKING
                    Some(false) => Some(true), // not (not TYPE_CHECKING)
                    None => None,
                }
            }
            _ => None,
        }
    }

    /// Check if a module import has side effects
    fn is_side_effect_import(&self, module_name: &str) -> bool {
        matches!(
            module_name,
            "antigravity"
                | "this"
                | "__hello__"
                | "__phello__"
                | "site"
                | "sitecustomize"
                | "usercustomize"
                | "readline"
                | "rlcompleter"
                | "turtle"
                | "tkinter"
                | "webbrowser"
                | "platform"
                | "locale"
                | "os"
                | "sys"
                | "logging"
                | "warnings"
                | "encodings"
                | "pygame"
                | "matplotlib"
        ) || module_name.starts_with('_')
    }

    /// Check if this is a static `importlib.import_module` call.
    ///
    /// A callee whose base name is rebound by a local binding (function parameter,
    /// assignment, loop variable) is not recognized: the call dispatches to that
    /// binding's own `import_module` at runtime, not to `importlib`.
    fn is_static_importlib_call(&self, call: &ExprCall) -> bool {
        match &*call.func {
            // importlib.import_module(...) or il.import_module(...) where il is an alias
            Expr::Attribute(ExprAttribute { attr, value, .. }) => {
                if attr.as_str() == "import_module"
                    && let Expr::Name(ExprName { id, .. }) = &**value
                {
                    let name = id.as_str();
                    if self.is_name_shadowed(name) {
                        return false;
                    }
                    // Check if it's importlib directly or an alias to importlib
                    return name == "importlib"
                        || self
                            .lookup_imported_name(name)
                            .is_some_and(|module| module == "importlib");
                }
            }
            // import_module(...) or im(...) where im is an alias
            Expr::Name(ExprName { id, .. }) => {
                let name = id.as_str();
                if self.is_name_shadowed(name) {
                    return false;
                }
                // Direct check for import_module
                if name == "import_module" && self.has_importlib {
                    return true;
                }
                // Check if this is an alias for import_module
                // Look for imports like "from importlib import import_module as im"
                if let Some(_import_info) = self.imports.iter().find(|imp| {
                    if imp.import_type == ImportType::From {
                        imp.module_name.as_deref() == Some("importlib")
                            && imp.names.iter().any(|(orig, alias)| {
                                orig == "import_module" && alias.as_deref() == Some(name)
                            })
                    } else {
                        false
                    }
                }) {
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    /// Return whether a call WOULD be a static `importlib.import_module` call
    /// except that its base name is rebound inside conditional control flow.
    ///
    /// The import binding remains possible at runtime (`import importlib; if
    /// use_custom: importlib = custom; importlib.import_module("helper")` with
    /// the branch not taken), so the call must stay verbatim while its literal
    /// target is recorded as a preserved runtime dependency.
    fn is_conditionally_shadowed_importlib_call(&self, call: &ExprCall) -> bool {
        let base_name = match &*call.func {
            Expr::Attribute(ExprAttribute { attr, value, .. })
                if attr.as_str() == "import_module" =>
            {
                let Expr::Name(ExprName { id, .. }) = &**value else {
                    return false;
                };
                id.as_str()
            }
            Expr::Name(ExprName { id, .. }) => id.as_str(),
            _ => return false,
        };
        // A hard (unconditional) rebinding kills the alias outright
        if self.is_name_shadowed(base_name) || !self.is_name_conditionally_shadowed(base_name) {
            return false;
        }
        match &*call.func {
            Expr::Attribute(_) => {
                base_name == "importlib"
                    || self
                        .lookup_imported_name(base_name)
                        .is_some_and(|module| module == "importlib")
            }
            Expr::Name(_) => {
                (base_name == "import_module" && self.has_importlib)
                    || self.imports.iter().any(|imp| {
                        imp.import_type == ImportType::From
                            && imp.module_name.as_deref() == Some("importlib")
                            && imp.names.iter().any(|(orig, alias)| {
                                orig == "import_module"
                                    && (alias.as_deref() == Some(base_name)
                                        || (alias.is_none() && base_name == "import_module"))
                            })
                    })
            }
            _ => false,
        }
    }

    /// Extract literal module name from `importlib.import_module` call.
    ///
    /// Only string literals are recognized, supplied either as the first positional
    /// argument or as the `name=` keyword argument.
    fn extract_literal_module_name(&self, call: &ExprCall) -> Option<String> {
        crate::python::importlib_call::literal_module_name(call).map(ToOwned::to_owned)
    }

    /// Resolve a dynamic `import_module` name argument of the form
    /// `<imported module>.__name__` (first positional or `name=` keyword): the
    /// value is statically known through this module's import bindings, so the
    /// target can be recorded as a preserved runtime dependency even though the
    /// call itself stays verbatim.
    fn resolve_imported_dunder_name_argument(&self, call: &ExprCall) -> Option<String> {
        let argument = call.arguments.args.first().or_else(|| {
            call.arguments
                .keywords
                .iter()
                .find(|keyword| {
                    keyword
                        .arg
                        .as_ref()
                        .is_some_and(|argument| argument.as_str() == "name")
                })
                .map(|keyword| &keyword.value)
        })?;
        let Expr::Attribute(attribute) = argument else {
            return None;
        };
        if attribute.attr.as_str() != "__name__" {
            return None;
        }
        let Expr::Name(base) = &*attribute.value else {
            return None;
        };
        if self.is_name_shadowed(base.id.as_str()) {
            return None;
        }
        self.lookup_imported_name(base.id.as_str()).cloned()
    }

    /// Extract the package context of a static `importlib.import_module` call.
    ///
    /// Only string-literal contexts are recognized, supplied either as the second
    /// positional argument or as the `package=` keyword argument.
    fn extract_package_context(&self, call: &ExprCall) -> Option<String> {
        crate::python::importlib_call::literal_package_context(call).map(ToOwned::to_owned)
    }

    /// Record an import statement
    fn record_import(&mut self, stmt: &StmtImport) {
        for alias in &stmt.names {
            let module_name = alias.name.to_string();
            let imported_as = alias
                .asname
                .as_ref()
                .map_or_else(|| module_name.clone(), ToString::to_string);

            // Track the import mapping
            self.insert_imported_name(imported_as.clone(), module_name.clone());

            // Check if we're importing importlib
            if module_name == "importlib" {
                self.has_importlib = true;
            }

            let import = DiscoveredImport {
                module_name: Some(module_name),
                names: vec![(
                    alias.name.to_string(),
                    alias.asname.as_ref().map(ToString::to_string),
                )],
                location: self.current_location(),
                range: stmt.range,
                level: 0,
                import_type: ImportType::Direct,
                execution_contexts: FxIndexSet::default(),
                is_used_in_init: false,
                is_movable: false,
                is_type_checking_only: self.in_type_checking(),
                package_context: None,
            };
            self.imports.push(import);
        }
    }

    /// Record a from import statement
    fn record_import_from(&mut self, stmt: &StmtImportFrom) {
        let module_name = stmt.module.as_ref().map(ToString::to_string);

        let names: Vec<(String, Option<String>)> = stmt
            .names
            .iter()
            .map(|alias| {
                let name = alias.name.to_string();
                let asname = alias.asname.as_ref().map(ToString::to_string);

                // Track import mappings (also for relative imports with no module_name)
                let imported_as = asname.clone().unwrap_or_else(|| name.clone());
                // Encode level into the key to avoid conflating different relatives
                let module_key = match (module_name.as_ref(), stmt.level) {
                    (Some(m), 0) => format!("{m}.{name}"),
                    (Some(m), level) => format!(".{}{}.{}", ".".repeat(level as usize), m, name),
                    (None, level) if level > 0 => {
                        format!(".{}{}", ".".repeat(level as usize), name)
                    }
                    (None, _) => name.clone(),
                };
                self.insert_imported_name(imported_as, module_key);

                // Check if we're importing import_module from importlib
                if module_name.as_deref() == Some("importlib") && name == "import_module" {
                    self.has_importlib = true;
                }

                (name, asname)
            })
            .collect();

        let import_type = if stmt.level > 0 {
            ImportType::Relative { level: stmt.level }
        } else {
            ImportType::From
        };

        let import = DiscoveredImport {
            module_name,
            names,
            location: self.current_location(),
            range: stmt.range,
            level: stmt.level,
            import_type,
            execution_contexts: FxIndexSet::default(),
            is_used_in_init: false,
            is_movable: false,
            is_type_checking_only: self.in_type_checking(),
            package_context: None,
        };
        self.imports.push(import);
    }
}

impl<'a> SourceOrderVisitor<'a> for ImportDiscoveryVisitor<'a> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        match node {
            // Handle scope-creating nodes. StmtFunctionDef is fully handled in
            // `visit_stmt` (definition-time expressions must be visited in the
            // enclosing scope before the body-wide shadow set is installed).
            AnyNodeRef::StmtClassDef(class) => {
                self.scope_stack
                    .push(ScopeElement::Class(class.name.to_string()));
                self.imported_names_stack.push(FxIndexMap::default());
                self.shadowed_names_stack.push(FxIndexSet::default());
                self.conditionally_shadowed_names_stack
                    .push(FxIndexSet::default());
            }
            // Non-import bindings (assignments) are recorded in leave_node, after
            // the value expression is visited: Python evaluates the right-hand side
            // through the OLD binding before rebinding the target.
            AnyNodeRef::StmtFor(for_stmt) => {
                self.scope_stack.push(ScopeElement::For);
                Self::collect_binding_names(&for_stmt.target, &mut |name| {
                    self.insert_shadowed_name(name);
                });
            }
            AnyNodeRef::StmtWith(with_stmt) => {
                self.scope_stack.push(ScopeElement::With);
                for item in &with_stmt.items {
                    if let Some(optional_vars) = &item.optional_vars {
                        Self::collect_binding_names(optional_vars, &mut |name| {
                            self.insert_shadowed_name(name);
                        });
                    }
                }
            }
            // If handling moved to visit_stmt to distinguish body vs orelse TYPE_CHECKING
            AnyNodeRef::StmtWhile(_) => {
                self.scope_stack.push(ScopeElement::While);
            }
            AnyNodeRef::StmtTry(_) => {
                self.scope_stack.push(ScopeElement::Try);
            }
            _ => {}
        }
        TraversalSignal::Traverse
    }

    fn leave_node(&mut self, node: AnyNodeRef<'a>) {
        match node {
            // Clean up scope stack when leaving scope-creating nodes. The
            // definition's NAME then rebinds in the enclosing scope (recorded
            // after the definition-time expressions were visited): a later
            // `class importlib: ...` kills an earlier import alias.
            // StmtFunctionDef is fully handled in `visit_stmt`.
            AnyNodeRef::StmtClassDef(class) => {
                self.scope_stack.pop();
                self.imported_names_stack.pop();
                self.shadowed_names_stack.pop();
                self.conditionally_shadowed_names_stack.pop();
                self.insert_shadowed_name(class.name.to_string());
            }
            // Non-import bindings rebind names in the current scope. Recorded on
            // LEAVE, after the value expression is visited: Python evaluates the
            // right-hand side through the OLD binding before rebinding the target,
            // so `importlib = importlib.import_module("helper")` at module or
            // class scope must still discover `helper`. Function scopes are
            // unaffected: their body-wide shadows are precomputed on scope entry.
            AnyNodeRef::StmtAssign(assign) => {
                for target in &assign.targets {
                    Self::collect_binding_names(target, &mut |name| {
                        self.insert_shadowed_name(name);
                    });
                }
            }
            AnyNodeRef::StmtAnnAssign(assign) => {
                if assign.value.is_some() {
                    Self::collect_binding_names(&assign.target, &mut |name| {
                        self.insert_shadowed_name(name);
                    });
                }
            }
            // `del name` kills the binding: later uses raise NameError, so the
            // name must no longer be treated as an import alias
            AnyNodeRef::StmtDelete(delete_stmt) => {
                for target in &delete_stmt.targets {
                    Self::collect_binding_names(target, &mut |name| {
                        self.insert_shadowed_name(name);
                    });
                }
            }
            // If handling moved to visit_stmt
            AnyNodeRef::StmtWhile(_)
            | AnyNodeRef::StmtFor(_)
            | AnyNodeRef::StmtWith(_)
            | AnyNodeRef::StmtTry(_) => {
                self.scope_stack.pop();
            }
            _ => {}
        }
    }

    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            // Definition-time expressions of a `def` (decorators, parameter
            // defaults and annotations, return annotation) evaluate in the
            // ENCLOSING scope when the statement executes, BEFORE the function
            // scope exists: `def f(importlib=importlib.import_module("helper"))`
            // resolves `importlib` through the enclosing import. Visit them
            // before installing the body-wide shadow set, mirroring the Lambda
            // handling in `visit_expr`.
            Stmt::FunctionDef(func) => {
                for decorator in &func.decorator_list {
                    self.visit_expr(&decorator.expression);
                }
                if let Some(type_params) = &func.type_params {
                    for type_param in type_params.iter() {
                        match type_param {
                            ruff_python_ast::TypeParam::TypeVar(tv) => {
                                if let Some(bound) = &tv.bound {
                                    self.visit_expr(bound);
                                }
                                if let Some(default) = &tv.default {
                                    self.visit_expr(default);
                                }
                            }
                            ruff_python_ast::TypeParam::ParamSpec(ps) => {
                                if let Some(default) = &ps.default {
                                    self.visit_expr(default);
                                }
                            }
                            ruff_python_ast::TypeParam::TypeVarTuple(tvt) => {
                                if let Some(default) = &tvt.default {
                                    self.visit_expr(default);
                                }
                            }
                        }
                    }
                }
                for param in func
                    .parameters
                    .posonlyargs
                    .iter()
                    .chain(&func.parameters.args)
                    .chain(&func.parameters.kwonlyargs)
                {
                    if let Some(annotation) = &param.parameter.annotation {
                        self.visit_expr(annotation);
                    }
                    if let Some(default) = &param.default {
                        self.visit_expr(default);
                    }
                }
                if let Some(vararg) = &func.parameters.vararg
                    && let Some(annotation) = &vararg.annotation
                {
                    self.visit_expr(annotation);
                }
                if let Some(kwarg) = &func.parameters.kwarg
                    && let Some(annotation) = &kwarg.annotation
                {
                    self.visit_expr(annotation);
                }
                if let Some(returns) = &func.returns {
                    self.visit_expr(returns);
                }
                self.enter_function_scope(func);
                for body_stmt in &func.body {
                    self.visit_stmt(body_stmt);
                }
                self.scope_stack.pop();
                self.imported_names_stack.pop();
                self.shadowed_names_stack.pop();
                self.conditionally_shadowed_names_stack.pop();
                // The definition's NAME rebinds in the enclosing scope: a later
                // `def importlib(): ...` kills an earlier import alias
                self.insert_shadowed_name(func.name.to_string());
                return;
            }
            Stmt::If(if_stmt) => {
                // Determine which branch (if any) is TYPE_CHECKING
                let branch = Self::type_checking_branch(&if_stmt.test);

                // The test expression evaluates unconditionally (it may contain
                // walrus-bound import calls) — visit it OUTSIDE the branch scope
                self.visit_expr(&if_stmt.test);

                // Visit IF body
                self.scope_stack.push(ScopeElement::If);
                if matches!(branch, Some(true)) {
                    // `if TYPE_CHECKING:` - then-branch is type-checking
                    self.type_checking_stack.push(true);
                }
                for s in &if_stmt.body {
                    self.visit_stmt(s);
                }
                if matches!(branch, Some(true)) {
                    self.type_checking_stack.pop();
                }
                self.scope_stack.pop();

                // Visit ELIF/ELSE clauses
                for clause in &if_stmt.elif_else_clauses {
                    self.scope_stack.push(ScopeElement::If);

                    // elif tests evaluate only when earlier branches fail:
                    // visit them inside the conditional scope
                    if let Some(clause_test) = &clause.test {
                        self.visit_expr(clause_test);
                    }

                    // Check if this is an elif with TYPE_CHECKING condition
                    let elif_branch = clause.test.as_ref().and_then(Self::type_checking_branch);

                    if matches!(branch, Some(false)) && clause.test.is_none() {
                        // This is an else clause after `if not TYPE_CHECKING:`
                        self.type_checking_stack.push(true);
                    } else if matches!(elif_branch, Some(true)) {
                        // This is `elif TYPE_CHECKING:`
                        self.type_checking_stack.push(true);
                    } else if matches!(elif_branch, Some(false)) {
                        // This is `elif not TYPE_CHECKING:` (the else would be type-checking)
                        // But we're not handling that case's else here
                    }

                    for s in &clause.body {
                        self.visit_stmt(s);
                    }

                    if (matches!(branch, Some(false)) && clause.test.is_none())
                        || matches!(elif_branch, Some(true))
                    {
                        self.type_checking_stack.pop();
                    }
                    self.scope_stack.pop();
                }
                return; // We've manually traversed this node
            }
            Stmt::Import(import_stmt) => {
                log::debug!("Processing import statement");
                self.record_import(import_stmt);
            }
            Stmt::ImportFrom(import_from) => {
                log::debug!("Processing import from statement");
                self.record_import_from(import_from);
            }
            Stmt::Assign(_) => {
                log::debug!("Processing assignment statement");
                // ImportlibStatic imports are handled in visit_expr
            }
            _ => {}
        }

        // Continue traversal to children
        walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Call(call) => {
                // Check for importlib.import_module("literal"). Two statically
                // resolvable shapes bundle their target: fully discardable arguments
                // (the call is replaced by module access) and the evaluable-package
                // form (`import_module("pkg", package=touch())`, rewritten so the
                // extra argument is still evaluated). Opaque argument shapes with a
                // literal absolute name keep the call verbatim but record the target
                // as a preserved runtime dependency.
                if self.is_static_importlib_call(call) {
                    if crate::python::importlib_call::arguments_safely_discardable(call)
                        || crate::python::importlib_call::evaluable_package_argument(call).is_some()
                    {
                        if let Some(module_name) = self.extract_literal_module_name(call) {
                            let package_context = self.extract_package_context(call);
                            log::debug!(
                                "Found static importlib call for module: {module_name}, package: \
                                 {package_context:?}"
                            );

                            // Determine import level for relative imports
                            let level = if module_name.starts_with('.') {
                                module_name.chars().take_while(|&c| c == '.').count() as u32
                            } else {
                                0
                            };

                            // Track this as an import
                            let import = DiscoveredImport {
                                module_name: Some(module_name),
                                names: vec![], // No specific names for direct module import
                                location: self.current_location(),
                                range: call.range(),
                                level,
                                import_type: ImportType::ImportlibStatic,
                                execution_contexts: FxIndexSet::default(),
                                is_used_in_init: false,
                                is_movable: false,
                                is_type_checking_only: self.in_type_checking(),
                                package_context,
                            };
                            self.imports.push(import);

                            // Do not add to imported_names: importlib.import_module returns a
                            // value assigned to a variable, but it does not bind `module_name`
                            // in scope.
                        } else if let Some(module_name) =
                            self.resolve_imported_dunder_name_argument(call)
                        {
                            // `import_module(provider.__name__)` where `provider` is
                            // import-bound: the target is statically known even though
                            // the call stays verbatim, so record it as a preserved
                            // runtime dependency (bundled targets are then registered
                            // with the meta-path finder)
                            log::debug!(
                                "Found preserved importlib call resolving an imported module's \
                                 __name__: {module_name}"
                            );
                            let import = DiscoveredImport {
                                module_name: Some(module_name),
                                names: vec![],
                                location: self.current_location(),
                                range: call.range(),
                                level: 0,
                                import_type: ImportType::ImportlibPreserved,
                                execution_contexts: FxIndexSet::default(),
                                is_used_in_init: false,
                                is_movable: false,
                                is_type_checking_only: self.in_type_checking(),
                                package_context: None,
                            };
                            self.imports.push(import);
                        }
                    } else if !crate::python::importlib_call::statically_raises_type_error(call)
                        && let Some(module_name) = self
                            .extract_literal_module_name(call)
                            .or_else(|| self.resolve_imported_dunder_name_argument(call))
                    {
                        // Opaque argument shapes (e.g. `import_module("pkg", **kw)`)
                        // keep the call verbatim, but the target is still a runtime
                        // dependency: it must stay installed and reach requirements
                        // generation. The target is known for absolute literals AND
                        // for `import_module(provider.__name__)` where `provider`
                        // is import-bound; RELATIVE literals record their level and
                        // package context so extraction can resolve the absolute
                        // candidate (a bundled backend must register with the
                        // finder or an isolated deployment fails). Calls statically
                        // known to raise TypeError never import their target and
                        // record nothing.
                        log::debug!(
                            "Found preserved importlib call for module: {module_name} (arguments \
                             not safely discardable)"
                        );
                        let level = module_name.chars().take_while(|&c| c == '.').count() as u32;
                        let package_context = if level > 0 {
                            self.extract_package_context(call)
                        } else {
                            None
                        };
                        if level > 0
                            && package_context.is_none()
                            && !crate::python::importlib_call::package_argument_is_dunder_package(
                                call,
                            )
                        {
                            // A relative target with an OPAQUE anchor that is
                            // not provably __package__: the runtime call may
                            // anchor at ANY package, so no static candidate
                            // exists — registering the containing package's
                            // guess would resolve the WRONG module. The call
                            // stays verbatim and unresolved.
                            log::debug!(
                                "Skipping preserved relative importlib call '{module_name}': its \
                                 package anchor is opaque and not __package__"
                            );
                        } else {
                            let import = DiscoveredImport {
                                module_name: Some(module_name),
                                names: vec![],
                                location: self.current_location(),
                                range: call.range(),
                                level,
                                import_type: ImportType::ImportlibPreserved,
                                execution_contexts: FxIndexSet::default(),
                                is_used_in_init: false,
                                is_movable: false,
                                is_type_checking_only: self.in_type_checking(),
                                package_context,
                            };
                            self.imports.push(import);
                        }
                    }
                } else if self.is_conditionally_shadowed_importlib_call(call)
                    && !crate::python::importlib_call::statically_raises_type_error(call)
                    && let Some(module_name) = self
                        .extract_literal_module_name(call)
                        .or_else(|| self.resolve_imported_dunder_name_argument(call))
                    && !module_name.starts_with('.')
                {
                    // The importlib binding is rebound only inside conditional
                    // control flow, so it remains possible at runtime: keep the
                    // call verbatim but record its literal target as a preserved
                    // runtime dependency (bundled targets are registered with
                    // the meta-path finder, external ones reach requirements)
                    log::debug!(
                        "Found preserved importlib call for module: {module_name} (importlib \
                         binding conditionally rebound)"
                    );
                    let import = DiscoveredImport {
                        module_name: Some(module_name),
                        names: vec![],
                        location: self.current_location(),
                        range: call.range(),
                        level: 0,
                        import_type: ImportType::ImportlibPreserved,
                        execution_contexts: FxIndexSet::default(),
                        is_used_in_init: false,
                        is_movable: false,
                        is_type_checking_only: self.in_type_checking(),
                        package_context: None,
                    };
                    self.imports.push(import);
                }
            }
            Expr::Name(ExprName { id, range, .. }) => {
                let name = id.to_string();

                // Check if this is an imported name
                if self.lookup_imported_name(&name).is_some() {
                    let context = self.get_current_execution_context();

                    // Record usage
                    self.name_usage
                        .entry(name.clone())
                        .or_default()
                        .push(ImportUsage {
                            _location: *range,
                            _context: context,
                            _name_used: name.clone(),
                        });

                    // Update the import's execution contexts
                    if let Some(module_source) = self.lookup_imported_name(&name).cloned() {
                        // Find the corresponding import and update its contexts
                        for import in &mut self.imports {
                            if import.module_name.as_ref() == Some(&module_source)
                                || import
                                    .names
                                    .iter()
                                    .any(|(n, alias)| alias.as_ref().unwrap_or(n) == &name)
                            {
                                import.execution_contexts.insert(context);
                                if matches!(
                                    context,
                                    ExecutionContext::ClassMethod { is_init: true }
                                ) {
                                    import.is_used_in_init = true;
                                }
                            }
                        }
                    }
                }
            }
            // Lambda parameters bind their own function scope: defaults evaluate in
            // the ENCLOSING scope, while the body must not resolve a parameter name
            // to an enclosing import (`lambda importlib: importlib.import_module(x)`
            // dispatches to the argument at runtime)
            Expr::Lambda(lambda) => {
                if let Some(parameters) = &lambda.parameters {
                    for param in parameters
                        .posonlyargs
                        .iter()
                        .chain(&parameters.args)
                        .chain(&parameters.kwonlyargs)
                    {
                        if let Some(default) = &param.default {
                            self.visit_expr(default);
                        }
                    }
                }
                let mut parameter_names = FxIndexSet::default();
                if let Some(parameters) = &lambda.parameters {
                    for param in parameters
                        .posonlyargs
                        .iter()
                        .chain(&parameters.args)
                        .chain(&parameters.kwonlyargs)
                    {
                        parameter_names.insert(param.parameter.name.as_str().to_owned());
                    }
                    if let Some(vararg) = &parameters.vararg {
                        parameter_names.insert(vararg.name.as_str().to_owned());
                    }
                    if let Some(kwarg) = &parameters.kwarg {
                        parameter_names.insert(kwarg.name.as_str().to_owned());
                    }
                }
                // A walrus target anywhere in the body is LOCAL for the whole
                // lambda scope (a read before the assignment raises
                // UnboundLocalError, never resolving an enclosing import):
                // pre-collect those bindings like the parameters
                {
                    let mut walrus_targets: Vec<String> = Vec::new();
                    crate::visitors::utils::collect_lambda_scope_walrus_targets(
                        &lambda.body,
                        &mut walrus_targets,
                    );
                    parameter_names.extend(walrus_targets);
                }
                self.imported_names_stack.push(FxIndexMap::default());
                self.shadowed_names_stack.push(parameter_names);
                self.conditionally_shadowed_names_stack
                    .push(FxIndexSet::default());
                self.visit_expr(&lambda.body);
                self.imported_names_stack.pop();
                self.shadowed_names_stack.pop();
                self.conditionally_shadowed_names_stack.pop();
                return;
            }
            // Comprehension targets bind their own function scope. Python
            // evaluates the FIRST iterable in the enclosing scope, so imports
            // referenced there resolve to enclosing bindings; targets are then
            // introduced sequentially, each visible to the following clauses
            Expr::ListComp(_) | Expr::SetComp(_) | Expr::DictComp(_) | Expr::Generator(_) => {
                let generators: &[ruff_python_ast::Comprehension] = match expr {
                    Expr::ListComp(comp) => &comp.generators,
                    Expr::SetComp(comp) => &comp.generators,
                    Expr::DictComp(comp) => &comp.generators,
                    Expr::Generator(comp) => &comp.generators,
                    _ => unreachable!("matched comprehension variants only"),
                };
                // First iterable: enclosing scope
                if let Some(first) = generators.first() {
                    self.visit_expr(&first.iter);
                }
                self.imported_names_stack.push(FxIndexMap::default());
                self.shadowed_names_stack.push(FxIndexSet::default());
                self.conditionally_shadowed_names_stack
                    .push(FxIndexSet::default());
                for (index, comprehension) in generators.iter().enumerate() {
                    // Later iterables see the targets bound so far
                    if index > 0 {
                        self.visit_expr(&comprehension.iter);
                    }
                    let mut target_names: Vec<String> = Vec::new();
                    Self::collect_binding_names(&comprehension.target, &mut |name| {
                        target_names.push(name);
                    });
                    if let Some(top) = self.shadowed_names_stack.last_mut() {
                        top.extend(target_names);
                    }
                    for if_clause in &comprehension.ifs {
                        self.visit_expr(if_clause);
                    }
                }
                // Element expressions see every target
                match expr {
                    Expr::ListComp(comp) => self.visit_expr(&comp.elt),
                    Expr::SetComp(comp) => self.visit_expr(&comp.elt),
                    Expr::DictComp(comp) => {
                        if let Some(key) = &comp.key {
                            self.visit_expr(key);
                        }
                        self.visit_expr(&comp.value);
                    }
                    Expr::Generator(comp) => self.visit_expr(&comp.elt),
                    _ => unreachable!("matched comprehension variants only"),
                }
                self.imported_names_stack.pop();
                self.shadowed_names_stack.pop();
                self.conditionally_shadowed_names_stack.pop();
                return;
            }
            _ => {}
        }

        // Continue traversal
        walk_expr(self, expr);
    }
}

#[cfg(test)]
mod tests {
    use ruff_python_ast::visitor::source_order::SourceOrderVisitor;
    use ruff_python_parser::parse_module;

    use super::*;

    #[test]
    fn test_module_level_import() {
        let source = r"
import os
from sys import path
";
        let parsed = parse_module(source).expect("Failed to parse test module");
        let mut visitor = ImportDiscoveryVisitor::new();
        for stmt in &parsed.syntax().body {
            visitor.visit_stmt(stmt);
        }
        let imports = visitor.into_imports();

        assert_eq!(imports.len(), 2);
        assert_eq!(imports[0].module_name, Some("os".to_owned()));
        assert!(matches!(imports[0].location, ImportLocation::Module));
        assert!(matches!(imports[0].import_type, ImportType::Direct));
        assert_eq!(imports[1].module_name, Some("sys".to_owned()));
        assert_eq!(imports[1].names, vec![("path".to_owned(), None)]);
        assert!(matches!(imports[1].import_type, ImportType::From));
    }

    #[test]
    fn test_function_scoped_import() {
        let source = r"
def my_function():
    import json
    from datetime import datetime
    return json.dumps({})
";
        let parsed = parse_module(source).expect("Failed to parse test module");
        let mut visitor = ImportDiscoveryVisitor::new();
        for stmt in &parsed.syntax().body {
            visitor.visit_stmt(stmt);
        }
        let imports = visitor.into_imports();

        assert_eq!(imports.len(), 2);
        assert_eq!(imports[0].module_name, Some("json".to_owned()));
        assert!(matches!(
            imports[0].location,
            ImportLocation::Function(ref name) if name == "my_function"
        ));
        assert!(matches!(imports[0].import_type, ImportType::Direct));
        assert_eq!(imports[1].module_name, Some("datetime".to_owned()));
        assert_eq!(imports[1].names, vec![("datetime".to_owned(), None)]);
        assert!(matches!(imports[1].import_type, ImportType::From));
    }

    #[test]
    fn test_class_method_import() {
        let source = r"
class MyClass:
    def method(self):
        from collections import defaultdict
        return defaultdict(list)
";
        let parsed = parse_module(source).expect("Failed to parse test module");
        let mut visitor = ImportDiscoveryVisitor::new();
        for stmt in &parsed.syntax().body {
            visitor.visit_stmt(stmt);
        }
        let imports = visitor.into_imports();

        assert_eq!(imports.len(), 1);
        assert!(matches!(
            imports[0].location,
            ImportLocation::Method { ref class, ref method } if class == "MyClass" && method == "method"
        ));
    }

    #[test]
    fn test_conditional_import() {
        let source = r#"
if True:
    import platform
    if platform.system() == "Windows":
        import winreg
"#;
        let parsed = parse_module(source).expect("Failed to parse test module");
        let mut visitor = ImportDiscoveryVisitor::new();
        for stmt in &parsed.syntax().body {
            visitor.visit_stmt(stmt);
        }
        let imports = visitor.into_imports();

        assert_eq!(imports.len(), 2);
        assert!(matches!(
            imports[0].location,
            ImportLocation::Conditional { depth: 1 }
        ));
        assert!(matches!(
            imports[1].location,
            ImportLocation::Conditional { depth: 2 }
        ));
    }

    #[test]
    fn test_nested_function_in_method_not_misclassified() {
        let source = r"
class MyClass:
    def method(self):
        def nested_function():
            import os
            return os.path.join('a', 'b')
        return nested_function()
";
        let parsed = parse_module(source).expect("Failed to parse test module");
        let mut visitor = ImportDiscoveryVisitor::new();
        for stmt in &parsed.syntax().body {
            visitor.visit_stmt(stmt);
        }
        let imports = visitor.into_imports();

        assert_eq!(imports.len(), 1);
        // The import should be classified as Nested, not Method
        assert!(matches!(
            imports[0].location,
            ImportLocation::Nested(ref scopes) if scopes.len() == 3 &&
                matches!(&scopes[0], ScopeElement::Class(c) if c == "MyClass") &&
                matches!(&scopes[1], ScopeElement::Function(m) if m == "method") &&
                matches!(&scopes[2], ScopeElement::Function(f) if f == "nested_function")
        ));
    }

    #[test]
    fn test_type_checking_if_else() {
        // Test that else branch is NOT marked as type-checking when if branch is
        let source = r"
TYPE_CHECKING = False

if TYPE_CHECKING:
    import typing_extensions
else:
    import json
";
        let parsed = parse_module(source).expect("Failed to parse test module");
        let mut visitor = ImportDiscoveryVisitor::new();
        for stmt in &parsed.syntax().body {
            visitor.visit_stmt(stmt);
        }
        let imports = visitor.into_imports();

        assert_eq!(imports.len(), 2);

        // typing_extensions should be marked as type-checking only
        let typing_import = imports
            .iter()
            .find(|i| i.module_name == Some("typing_extensions".to_owned()))
            .expect("typing_extensions import not found");
        assert!(typing_import.is_type_checking_only);

        // json should NOT be marked as type-checking only
        let json_import = imports
            .iter()
            .find(|i| i.module_name == Some("json".to_owned()))
            .expect("json import not found");
        assert!(!json_import.is_type_checking_only);
    }

    #[test]
    fn test_type_checking_if_not_else() {
        // Test that else branch IS marked as type-checking when using 'if not TYPE_CHECKING'
        let source = r"
TYPE_CHECKING = False

if not TYPE_CHECKING:
    import json
else:
    import typing_extensions
";
        let parsed = parse_module(source).expect("Failed to parse test module");
        let mut visitor = ImportDiscoveryVisitor::new();
        for stmt in &parsed.syntax().body {
            visitor.visit_stmt(stmt);
        }
        let imports = visitor.into_imports();

        assert_eq!(imports.len(), 2);

        // json should NOT be marked as type-checking only (it's in the 'if not TYPE_CHECKING'
        // branch)
        let json_import = imports
            .iter()
            .find(|i| i.module_name == Some("json".to_owned()))
            .expect("json import not found");
        assert!(!json_import.is_type_checking_only);

        // typing_extensions should be marked as type-checking only (it's in the else branch)
        let typing_import = imports
            .iter()
            .find(|i| i.module_name == Some("typing_extensions".to_owned()))
            .expect("typing_extensions import not found");
        assert!(typing_import.is_type_checking_only);
    }

    #[test]
    fn test_importlib_static_discovery() {
        let source = r#"
import importlib
from importlib import import_module

# Direct importlib.import_module call
mod1 = importlib.import_module("json")

# Using imported import_module
mod2 = import_module("datetime")

# Dynamic import (should not be discovered)
module_name = "os"
mod3 = importlib.import_module(module_name)

# In a function
def load_module():
    return importlib.import_module("collections")
"#;
        let parsed = parse_module(source).expect("Failed to parse test module");
        let mut visitor = ImportDiscoveryVisitor::new();
        for stmt in &parsed.syntax().body {
            visitor.visit_stmt(stmt);
        }
        let imports = visitor.into_imports();

        // Should have: importlib, import_module, json, datetime, collections
        assert_eq!(imports.len(), 5);

        // First two are regular imports
        assert_eq!(imports[0].module_name, Some("importlib".to_owned()));
        assert!(matches!(imports[0].import_type, ImportType::Direct));

        assert_eq!(imports[1].module_name, Some("importlib".to_owned()));
        assert_eq!(imports[1].names, vec![("import_module".to_owned(), None)]);
        assert!(matches!(imports[1].import_type, ImportType::From));

        // Static importlib calls
        assert_eq!(imports[2].module_name, Some("json".to_owned()));
        assert!(matches!(
            imports[2].import_type,
            ImportType::ImportlibStatic
        ));
        assert!(matches!(imports[2].location, ImportLocation::Module));

        assert_eq!(imports[3].module_name, Some("datetime".to_owned()));
        assert!(matches!(
            imports[3].import_type,
            ImportType::ImportlibStatic
        ));
        assert!(matches!(imports[3].location, ImportLocation::Module));

        assert_eq!(imports[4].module_name, Some("collections".to_owned()));
        assert!(matches!(
            imports[4].import_type,
            ImportType::ImportlibStatic
        ));
        assert!(matches!(
            imports[4].location,
            ImportLocation::Function(ref name) if name == "load_module"
        ));
    }

    #[test]
    fn test_relative_imports() {
        let source = r"
from . import utils
from .. import parent_module
from ...package import sibling
";
        let parsed = parse_module(source).expect("Failed to parse test module");
        let mut visitor = ImportDiscoveryVisitor::new();
        for stmt in &parsed.syntax().body {
            visitor.visit_stmt(stmt);
        }
        let imports = visitor.into_imports();

        assert_eq!(imports.len(), 3);

        assert_eq!(imports[0].level, 1);
        assert!(matches!(
            imports[0].import_type,
            ImportType::Relative { level: 1 }
        ));

        assert_eq!(imports[1].level, 2);
        assert!(matches!(
            imports[1].import_type,
            ImportType::Relative { level: 2 }
        ));

        assert_eq!(imports[2].level, 3);
        assert!(matches!(
            imports[2].import_type,
            ImportType::Relative { level: 3 }
        ));
    }

    /// The package context of static `importlib.import_module` relative imports is
    /// captured from both the positional and the keyword `package=` argument forms,
    /// and the module name from both the positional and the keyword `name=` forms.
    #[test]
    fn test_importlib_static_package_context_positional_and_keyword() {
        let source = "\
import importlib
importlib.import_module('.positional', 'pkg_positional')
importlib.import_module('.keyword', package='pkg_keyword')
importlib.import_module(name='.kwname', package='pkg_kwname')
";
        let parsed = parse_module(source).expect("Failed to parse test module");
        let mut visitor = ImportDiscoveryVisitor::new();
        for stmt in &parsed.syntax().body {
            visitor.visit_stmt(stmt);
        }
        let imports = visitor.into_imports();

        let static_imports: Vec<_> = imports
            .iter()
            .filter(|import| matches!(import.import_type, ImportType::ImportlibStatic))
            .collect();
        assert_eq!(static_imports.len(), 3);

        assert_eq!(
            static_imports[0].module_name.as_deref(),
            Some(".positional")
        );
        assert_eq!(
            static_imports[0].package_context.as_deref(),
            Some("pkg_positional")
        );

        assert_eq!(static_imports[1].module_name.as_deref(), Some(".keyword"));
        assert_eq!(
            static_imports[1].package_context.as_deref(),
            Some("pkg_keyword")
        );

        assert_eq!(static_imports[2].module_name.as_deref(), Some(".kwname"));
        assert_eq!(
            static_imports[2].package_context.as_deref(),
            Some("pkg_kwname")
        );
    }
}
