use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use tree_sitter::{Node, Tree};

use crate::model::{SpecificationDefinition, SpecificationLivenessStatus};

pub(crate) struct SwiftSource {
    pub path: String,
    pub source: String,
    pub tree: Tree,
}

pub(super) struct SwiftLiveness<'a> {
    targets: Vec<Vec<&'a SwiftSource>>,
}

impl<'a> SwiftLiveness<'a> {
    pub(super) fn new(sources: &'a [SwiftSource], root: &Path) -> Self {
        let mut targets = Vec::new();
        for manifest in sources {
            let Some(package) = package_prefix(&manifest.path) else {
                continue;
            };
            if has_alternate_manifest(root, package) != Some(false) {
                continue;
            }
            for name in default_targets(manifest).unwrap_or_default() {
                let directory = format!("{package}Sources/{name}/");
                let target = sources
                    .iter()
                    .filter(|source| source.path.starts_with(&directory))
                    .collect::<Vec<_>>();
                if !target.is_empty()
                    && target_sources_complete(root, &directory, &target) == Some(true)
                {
                    targets.push(target);
                }
            }
        }
        Self { targets }
    }

    pub(super) fn classify(
        &self,
        definition: &SpecificationDefinition,
    ) -> (SpecificationLivenessStatus, String) {
        if let Some(evidence) = self.evidence(definition) {
            return (SpecificationLivenessStatus::Live, evidence);
        }
        (
            SpecificationLivenessStatus::Unknown,
            "no resolved Swift Specification evaluation in a complete conventional SwiftPM application target"
                .to_owned(),
        )
    }

    fn evidence(&self, definition: &SpecificationDefinition) -> Option<String> {
        let target = self
            .targets
            .iter()
            .find(|target| target.iter().any(|source| source.path == definition.path))?;
        let declaration_source = target
            .iter()
            .find(|source| source.path == definition.path)?;
        let bytes = declaration_source.source.as_bytes();
        let root = declaration_source.tree.root_node();
        let declaration = children(root).find(|node| {
            let position = node.start_position();
            node.kind() == "class_declaration"
                && position.row + 1 == definition.line
                && position.column + 1 == definition.column
                && field_text(*node, "declaration_kind", bytes) == Some("struct")
                && field_text(*node, "name", bytes) == Some(&definition.name)
        })?;
        if has_build_directive(root, bytes)
            || child(declaration, "type_parameters").is_some()
            || !has_specification_conformance(declaration, bytes)
            || !has_synthesized_initializer(declaration, bytes)
        {
            return None;
        }
        let (input_type, result_type) = evaluator_signature(declaration, bytes)?;
        let explicit_bool = input_uses_implicit_swift("Swift.Bool", target) == Some(false);
        let implicit_bool = input_uses_implicit_swift("Bool", target) == Some(true);
        let is_swift_bool = |spelling, source| match spelling {
            Some("Swift.Bool") => explicit_bool,
            Some("Bool") => implicit_bool && !imports_other_modules(source),
            _ => false,
        };
        if !is_swift_bool(Some(result_type), declaration_source) {
            return None;
        }
        let input_uses_implicit_swift = input_uses_implicit_swift(input_type, target)?;
        if input_uses_implicit_swift && imports_other_modules(declaration_source) {
            return None;
        }
        let declared_name = declaration.child_by_field_name("name")?;
        for source in target {
            let source_bytes = source.source.as_bytes();
            if any_node(source.tree.root_node(), |node| {
                (node != declared_name
                    && matches!(node.kind(), "simple_identifier" | "type_identifier")
                    && identifier(node, source_bytes) == definition.name
                    && is_name_binding(node))
                    || matches!(node.kind(), "attribute" | "macro_invocation")
                    || has_competing_extension(node, &definition.name, source_bytes)
            }) {
                return None;
            }
        }

        for source in target {
            if !source.source.contains(&definition.name)
                || has_build_directive(source.tree.root_node(), source.source.as_bytes())
                || (input_uses_implicit_swift && imports_other_modules(source))
                || (source.path != definition.path && is_file_private(declaration, bytes))
            {
                continue;
            }
            let mut evidence = None;
            any_node(source.tree.root_node(), |node| {
                if !is_top_level_function(node) {
                    return false;
                }
                let bytes = source.source.as_bytes();
                let returns_bool = is_swift_bool(field_text(node, "return_type", bytes), source);
                evidence = find_evaluation(node, bytes, &definition.name, input_type, returns_bool);
                evidence.is_some()
            });
            if let Some((constructor, application)) = evidence {
                let construct = constructor.start_position();
                let apply = application.start_position();
                return Some(format!(
                    "resolved Swift isSatisfiedBy call at {}:{}:{} from constructor at {}:{}:{}",
                    source.path,
                    apply.row + 1,
                    apply.column + 1,
                    source.path,
                    construct.row + 1,
                    construct.column + 1,
                ));
            }
        }
        None
    }
}

// A member of a standalone enum or type without bases cannot inherit a
// constructor-name shadow from an unresolved base or extension owner.
fn is_top_level_function(node: Node<'_>) -> bool {
    node.kind() == "function_declaration"
        && node.parent().is_some_and(|parent| {
            parent.kind() == "source_file"
                || (matches!(parent.kind(), "class_body" | "enum_class_body")
                    && parent.parent().is_some_and(|owner| {
                        owner
                            .parent()
                            .is_some_and(|scope| scope.kind() == "source_file")
                            && owner
                                .child_by_field_name("declaration_kind")
                                .is_some_and(|kind| {
                                    matches!(kind.kind(), "struct" | "enum" | "class")
                                })
                            && child(owner, "inheritance_specifier").is_none()
                    }))
        })
}

// This subset reads a literal Package(...) declaration and conventional target
// locations without evaluating Package.swift or running SwiftPM.
fn package_prefix(path: &str) -> Option<&str> {
    path.strip_suffix("Package.swift")
        .filter(|prefix| prefix.is_empty() || prefix.ends_with('/'))
}

// Walk paths below the canonical measurement root and reject symlinks
// in every directory component. The inventory uses names and file types only.
fn checked_directory(root: &Path, relative: &str) -> Option<PathBuf> {
    let mut directory = root.to_path_buf();
    for component in Path::new(relative).components() {
        let Component::Normal(name) = component else {
            return None;
        };
        directory.push(name);
        if !directory.symlink_metadata().ok()?.is_dir() {
            return None;
        }
    }
    Some(directory)
}

fn has_alternate_manifest(root: &Path, package: &str) -> Option<bool> {
    for entry in fs::read_dir(checked_directory(root, package)?).ok()? {
        let name = entry.ok()?.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.starts_with("Package@") && name.ends_with(".swift"))
        {
            return Some(true);
        }
    }
    Some(false)
}

fn target_sources_complete(root: &Path, directory: &str, target: &[&SwiftSource]) -> Option<bool> {
    let mut selected = target
        .iter()
        .map(|source| Path::new(&source.path))
        .collect::<HashSet<_>>();
    let mut directories = vec![checked_directory(root, directory)?];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            let path = entry.path();
            if kind.is_symlink() {
                return Some(false);
            }
            if kind.is_dir() {
                directories.push(path);
            } else if path.extension().is_some_and(|ext| ext == "swift")
                && (!kind.is_file()
                    || entry.file_name() == "Package.swift"
                    || !selected.remove(path.strip_prefix(root).ok()?))
            {
                return Some(false);
            }
        }
    }
    Some(selected.is_empty())
}

fn default_targets(manifest: &SwiftSource) -> Option<HashSet<&str>> {
    let source = manifest.source.as_bytes();
    let root = manifest.tree.root_node();
    if root.has_error()
        || has_build_directive(root, source)
        || !children(root).any(|node| {
            node.kind() == "import_declaration"
                && child(node, "identifier")
                    .is_some_and(|name| text(name, source) == "PackageDescription")
        })
    {
        return None;
    }
    let declarations = children(root)
        .filter(|node| {
            !matches!(
                node.kind(),
                "comment" | "multiline_comment" | "import_declaration"
            )
        })
        .collect::<Vec<_>>();
    let [declaration] = declarations.as_slice() else {
        return None;
    };
    let ("package", call) = simple_let(*declaration, source)? else {
        return None;
    };
    let (callee, arguments) = call_parts(call)?;
    if identifier(callee, source) != "Package" {
        return None;
    }
    let targets = labeled_argument(arguments, "targets", source)?;
    if targets.kind() != "array_literal" {
        return None;
    }

    let mut names = HashSet::new();
    let mut seen = HashSet::new();
    for target in
        children(targets).filter(|node| !matches!(node.kind(), "comment" | "multiline_comment"))
    {
        let (callee, arguments) = call_parts(target)?;
        let kind = field_text(callee, "target", source)?;
        if callee.kind() != "prefix_expression" || field_text(callee, "operation", source)? != "." {
            return None;
        }
        if value_arguments(arguments).any(|argument| match field_text(argument, "name", source) {
            Some("name" | "dependencies") => false,
            Some("resources") if kind == "testTarget" => false,
            _ => true,
        }) {
            return None;
        }
        let name = labeled_argument(arguments, "name", source)?;
        let name_parts = children(name).collect::<Vec<_>>();
        let [name_text] = name_parts.as_slice() else {
            return None;
        };
        if name.kind() != "line_string_literal" || name_text.kind() != "line_str_text" {
            return None;
        }
        let name = text(*name_text, source);
        if !matches!(
            Path::new(name).components().collect::<Vec<_>>().as_slice(),
            [Component::Normal(_)]
        ) || name.contains(['/', '\\'])
            || !seen.insert(name)
        {
            return None;
        }
        match kind {
            "target" | "executableTarget" => {
                names.insert(name);
            }
            "testTarget" => {}
            _ => return None,
        }
    }
    Some(names)
}

fn is_file_private(node: Node<'_>, source: &[u8]) -> bool {
    child(node, "modifiers").is_some_and(|modifiers| {
        children(modifiers).any(|modifier| {
            modifier.kind() == "visibility_modifier"
                && matches!(text(modifier, source), "private" | "fileprivate")
        })
    })
}

fn has_specification_conformance(node: Node<'_>, source: &[u8]) -> bool {
    let mut bases = children(node).filter(|child| child.kind() == "inheritance_specifier");
    matches!(
        bases
            .next()
            .and_then(|base| field_text(base, "inherits_from", source)),
        Some("Specification" | "SpecificationCore.Specification")
    ) && bases.next().is_none()
}

// This subset uses only the synthesized zero-argument initializer of a
// struct without instance storage. Explicit and generated initializers may
// return Optional<Self> or change overload selection.
fn has_synthesized_initializer(node: Node<'_>, source: &[u8]) -> bool {
    node.child_by_field_name("body").is_some_and(|body| {
        children(body).all(|member| match member.kind() {
            "comment" | "multiline_comment" | "function_declaration" => true,
            "property_declaration" => child(member, "modifiers").is_some_and(|modifiers| {
                children(modifiers).any(|modifier| {
                    modifier.kind() == "property_modifier" && text(modifier, source) == "static"
                })
            }),
            _ => false,
        })
    })
}

fn evaluator_signature<'a>(node: Node<'_>, source: &'a [u8]) -> Option<(&'a str, &'a str)> {
    let body = node.child_by_field_name("body")?;
    let mut methods = children(body).filter(|member| {
        member
            .child_by_field_name("name")
            .is_some_and(|name| identifier(name, source) == "isSatisfiedBy")
    });
    let method = methods.next()?;
    if methods.next().is_some()
        || method.kind() != "function_declaration"
        || method.child_by_field_name("body").is_none()
        || is_file_private(method, source)
        || method.children(&mut method.walk()).any(|node| {
            matches!(
                node.kind(),
                "async" | "throws" | "throws_clause" | "type_parameters"
            ) || (node.kind() == "modifiers"
                && children(node).any(|modifier| {
                    matches!(text(modifier, source), "static" | "class")
                        || modifier.kind() == "attribute"
                }))
        })
    {
        return None;
    }
    let mut parameters = children(method).filter(|child| child.kind() == "parameter");
    let parameter = parameters.next()?;
    let input = plain_input_type(parameter)?;
    let spelling = text(input, source);
    let parts = children(input).collect::<Vec<_>>();
    let simple = match parts.as_slice() {
        [name] => name.kind() == "type_identifier",
        [module, name] => {
            module.kind() == "type_identifier"
                && spelling.starts_with("Swift.")
                && text(*module, source) == "Swift"
                && name.kind() == "type_identifier"
        }
        _ => false,
    };
    (parameters.next().is_none()
        && field_text(parameter, "external_name", source) == Some("_")
        && simple)
        .then_some((spelling, field_text(method, "return_type", source)?))
}

// A shared nominal declaration fixes an unqualified name in this target.
// Otherwise, only an unshadowed Swift prefix or import-free endpoints can
// fix the name without inspecting external modules.
fn input_uses_implicit_swift(spelling: &str, target: &[&SwiftSource]) -> Option<bool> {
    let swift_qualified = spelling.starts_with("Swift.");
    let binding_name = if swift_qualified {
        "Swift"
    } else {
        spelling.trim_matches('`')
    };
    let mut shared_nominal = false;
    for source in target {
        let root = source.tree.root_node();
        let bytes = source.source.as_bytes();
        if any_node(root, |node| {
            if !matches!(node.kind(), "type_identifier" | "simple_identifier")
                || identifier(node, bytes) != binding_name
                || !is_name_binding(node)
            {
                return false;
            }
            let Some(owner) = node.parent() else {
                return true;
            };
            if swift_qualified {
                return !owner
                    .parent()
                    .is_some_and(|parent| explicit_swift_import(parent, bytes));
            }
            if !shared_nominal
                && owner.kind() == "class_declaration"
                && owner.parent() == Some(root)
                && matches!(
                    field_text(owner, "declaration_kind", bytes),
                    Some("struct" | "enum" | "class" | "actor")
                )
                && child(owner, "type_parameters").is_none()
                && !is_file_private(owner, bytes)
                && !has_build_directive(root, bytes)
            {
                shared_nominal = true;
                false
            } else {
                true
            }
        }) {
            return None;
        }
    }
    Some(!swift_qualified && !shared_nominal)
}

fn explicit_swift_import(node: Node<'_>, source: &[u8]) -> bool {
    node.kind() == "import_declaration"
        && child(node, "identifier").is_some_and(|name| text(name, source) == "Swift")
}

fn imports_other_modules(source: &SwiftSource) -> bool {
    children(source.tree.root_node()).any(|node| {
        node.kind() == "import_declaration"
            && !explicit_swift_import(node, source.source.as_bytes())
    })
}

fn is_extension(node: Node<'_>, source: &[u8]) -> bool {
    node.kind() == "class_declaration"
        && field_text(node, "declaration_kind", source) == Some("extension")
}

// Extensions can introduce initializers and evaluator overloads through
// protocol constraints or aliases. Keep those targets unresolved.
fn has_competing_extension(node: Node<'_>, type_name: &str, source: &[u8]) -> bool {
    is_extension(node, source)
        && (node.child_by_field_name("name").is_some_and(|name| {
            children(name)
                .filter(|part| part.kind() == "type_identifier")
                .last()
                .is_some_and(|part| identifier(part, source) == type_name)
        }) || node.child_by_field_name("body").is_some_and(|body| {
            children(body).any(|member| {
                member.kind() == "init_declaration"
                    || member
                        .child_by_field_name("name")
                        .is_some_and(|name| identifier(name, source) == "isSatisfiedBy")
            })
        }))
}

// Inspect anonymous syntax as well: both a variadic T... and an implicitly
// unwrapped T! can have a direct user_type child for T.
fn plain_input_type(node: Node<'_>) -> Option<Node<'_>> {
    let names = match node.kind() {
        "parameter" => 1 + usize::from(node.child_by_field_name("external_name").is_some()),
        "type_annotation" => 0,
        _ => return None,
    };
    if node.child_count() != names + 2
        || (0..names).any(|index| {
            node.child(index)
                .is_none_or(|child| child.kind() != "simple_identifier")
        })
        || node.child(names)?.kind() != ":"
    {
        return None;
    }
    let ty = node.child(names + 1)?;
    (ty.kind() == "user_type").then_some(ty)
}

fn matches_input_type(node: Node<'_>, source: &[u8], input_type: &str) -> bool {
    plain_input_type(node).is_some_and(|ty| text(ty, source) == input_type)
}

fn find_evaluation<'tree>(
    function: Node<'tree>,
    source: &[u8],
    type_name: &str,
    input_type: &str,
    returns_bool: bool,
) -> Option<(Node<'tree>, Node<'tree>)> {
    let statements = child(function.child_by_field_name("body")?, "statements")?;
    let mut inputs = children(function)
        .filter(|node| node.kind() == "parameter" && matches_input_type(*node, source, input_type))
        .filter_map(|node| node.child_by_field_name("name"))
        .filter(|name| name.kind() == "simple_identifier")
        .map(|name| identifier(name, source))
        .collect::<HashSet<_>>();
    let mut rules = HashMap::new();
    for statement in children(statements) {
        // A guard can introduce a binding visible to following statements.
        // Declarations and guards invalidate prior binding facts before adding
        // any supported simple local declaration.
        if matches!(
            statement.kind(),
            "guard_statement"
                | "if_statement"
                | "property_declaration"
                | "function_declaration"
                | "class_declaration"
                | "typealias_declaration"
        ) {
            any_node(statement, |node| {
                if matches!(node.kind(), "simple_identifier" | "type_identifier")
                    && is_name_binding(node)
                {
                    let name = identifier(node, source);
                    rules.remove(name);
                    inputs.remove(name);
                }
                false
            });
        }
        // Never follow captured bindings or descend into a second lexical scope.
        if let Some(evidence) = find_boolean_call(statement, source, &rules, &inputs, returns_bool)
        {
            return Some(evidence);
        }
        if let Some(name) = simple_binding(statement, source)
            && child(statement, "type_annotation")
                .is_some_and(|annotation| matches_input_type(annotation, source, input_type))
        {
            inputs.insert(name);
        }
        if let Some((name, value)) = simple_let(statement, source)
            && let Some((callee, arguments)) = call_parts(value)
            && callee.kind() == "simple_identifier"
            && identifier(callee, source) == type_name
            && children(arguments).next().is_none()
        {
            rules.insert(name, callee);
        }
    }
    None
}

fn find_boolean_call<'tree>(
    statement: Node<'tree>,
    source: &[u8],
    rules: &HashMap<&str, Node<'tree>>,
    inputs: &HashSet<&str>,
    returns_bool: bool,
) -> Option<(Node<'tree>, Node<'tree>)> {
    let direct_call = |node| {
        let (callee, arguments) = call_parts(node)?;
        let mut arguments = children(arguments);
        let argument = arguments.next()?;
        if arguments.next().is_some()
            || argument.kind() != "value_argument"
            || argument.child_by_field_name("name").is_some()
        {
            return None;
        }
        let value = argument.child_by_field_name("value")?;
        let constructor = rules.get(evaluator_receiver(callee, source)?)?;
        (value.kind() == "simple_identifier" && inputs.contains(identifier(value, source)))
            .then_some((*constructor, node))
    };
    match statement.kind() {
        "if_statement"
            if !children(statement)
                .any(|child| matches!(child.kind(), "value_binding_pattern" | "pattern")) =>
        {
            statement
                .children_by_field_name("condition", &mut statement.walk())
                .find_map(direct_call)
        }
        "control_transfer_statement"
            if statement
                .child(0)
                .is_some_and(|token| token.kind() == "return") =>
        {
            let result = statement.child_by_field_name("result")?;
            if result.kind() == "ternary_expression" {
                result
                    .child_by_field_name("condition")
                    .and_then(direct_call)
            } else if returns_bool {
                direct_call(result)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn evaluator_receiver<'a>(node: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    if node.kind() != "navigation_expression" || node.child_count() != 2 {
        return None;
    }
    let target = node.child_by_field_name("target")?;
    let suffix = node.child_by_field_name("suffix")?;
    (target.kind() == "simple_identifier"
        && suffix
            .child_by_field_name("suffix")
            .is_some_and(|name| identifier(name, source) == "isSatisfiedBy"))
    .then(|| identifier(target, source))
}

fn is_name_binding(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    if matches!(parent.kind(), "pattern" | "type_parameter") {
        return true;
    }
    if parent.kind() == "identifier"
        && parent
            .parent()
            .is_some_and(|node| node.kind() == "import_declaration")
    {
        return true;
    }
    let field_is = |field| {
        parent
            .children_by_field_name(field, &mut parent.walk())
            .any(|child| child == node)
    };
    field_is("bound_identifier")
        || (matches!(
            parent.kind(),
            "class_declaration"
                | "protocol_declaration"
                | "function_declaration"
                | "parameter"
                | "typealias_declaration"
                | "associatedtype_declaration"
                | "macro_declaration"
                | "enum_entry"
        ) && field_is("name")
            && !(parent.kind() == "class_declaration"
                && parent
                    .child_by_field_name("declaration_kind")
                    .is_some_and(|kind| kind.kind() == "extension")))
}

fn simple_binding<'a>(node: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    if node.kind() != "property_declaration" || node.child_by_field_name("computed_value").is_some()
    {
        return None;
    }
    let patterns = node
        .children_by_field_name("name", &mut node.walk())
        .filter(|child| child.kind() == "pattern")
        .collect::<Vec<_>>();
    let [pattern] = patterns.as_slice() else {
        return None;
    };
    let binding = pattern.child_by_field_name("bound_identifier")?;
    (pattern.named_child_count() == 1 && binding.kind() == "simple_identifier")
        .then(|| identifier(binding, source))
}

fn simple_let<'tree, 'source>(
    node: Node<'tree>,
    source: &'source [u8],
) -> Option<(&'source str, Node<'tree>)> {
    let name = simple_binding(node, source)?;
    let value = node.child_by_field_name("value")?;
    (field_text(child(node, "value_binding_pattern")?, "mutability", source) == Some("let")
        && child(node, "type_annotation").is_none()
        && child(node, "modifiers").is_none())
    .then_some((name, value))
}

fn call_parts(node: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    if node.kind() != "call_expression" {
        return None;
    }
    let parts = children(node).collect::<Vec<_>>();
    let [callee, suffix] = parts.as_slice() else {
        return None;
    };
    let arguments = child(*suffix, "value_arguments")?;
    (suffix.kind() == "call_suffix" && suffix.named_child_count() == 1)
        .then_some((*callee, arguments))
}

fn value_arguments(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    children(node).filter(|node| node.kind() == "value_argument")
}

fn labeled_argument<'tree>(node: Node<'tree>, label: &str, source: &[u8]) -> Option<Node<'tree>> {
    let mut matches =
        children(node).filter(|argument| field_text(*argument, "name", source) == Some(label));
    let value = matches.next()?.child_by_field_name("value")?;
    matches.next().is_none().then_some(value)
}

fn has_build_directive(node: Node<'_>, source: &[u8]) -> bool {
    any_node(node, |node| {
        node.kind() == "directive" && text(node, source).starts_with("#")
    })
}

fn any_node<'tree>(node: Node<'tree>, mut predicate: impl FnMut(Node<'tree>) -> bool) -> bool {
    fn visit<'tree>(node: Node<'tree>, predicate: &mut impl FnMut(Node<'tree>) -> bool) -> bool {
        predicate(node) || children(node).any(|child| visit(child, predicate))
    }
    visit(node, &mut predicate)
}

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.named_child_count()).filter_map(move |index| node.named_child(index))
}

fn child<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    children(node).find(|node| node.kind() == kind)
}

fn identifier<'a>(node: Node<'_>, source: &'a [u8]) -> &'a str {
    text(node, source).trim_matches('`')
}

fn field_text<'a>(node: Node<'_>, field: &str, source: &'a [u8]) -> Option<&'a str> {
    Some(text(node.child_by_field_name(field)?, source))
}

fn text<'a>(node: Node<'_>, source: &'a [u8]) -> &'a str {
    node.utf8_text(source).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::model::SpecificationLivenessStatus::{Live, Unknown};
    use crate::scan::scan_with_scope;
    use crate::scope::ScopeManifest;

    const PACKAGE: &str = r#"
import PackageDescription
let package = Package(name: "Fixture", targets: [.target(name: "Core"), .target(name: "Other"), .testTarget(name: "CoreTests")])
"#;
    const PACKAGE_WITH_TEST_RESOURCES: &str = r#"
import PackageDescription
let package = Package(name: "Fixture", targets: [
    .target(name: "Core"),
    .testTarget(name: "CoreTests", dependencies: ["Core"], resources: [.copy("Fixtures")])
])
"#;
    const RULE: &str = r#"
struct Ready: Specification {
    func isSatisfiedBy(_ input: String) -> Bool { !input.isEmpty }
}
"#;
    const OPTIONAL_MAP: &str = r#"func evaluate(_ input: String) -> Bool {
    let effective: String?
    if input.isEmpty { effective = nil } else { effective = input }
    let rule = Ready()
    return effective.map(rule.isSatisfiedBy) == true
}
"#;

    fn write(root: &std::path::Path, path: &str, source: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }

    #[test]
    fn swift_direct_liveness_requires_resolved_application_evidence() {
        let scope = ScopeManifest::parse(
            "schema_version=1\n[[source_sets]]\nrole='application'\npaths=['.']\n\
             [[source_sets]]\nrole='test'\npaths=['Tests', 'Sources/Core/Test.swift']",
        )
        .unwrap();
        let cases = [
            ("resolved", "Sources/Core/Consumer.swift", DIRECT.to_owned(), None, PACKAGE, Live),
            ("test target resources", "Sources/Core/Consumer.swift", DIRECT.to_owned(),
                None, PACKAGE_WITH_TEST_RESOURCES, Live),
            ("only construction", "Sources/Core/Consumer.swift",
                DIRECT.replace("return rule.isSatisfiedBy(input)", "return true"),
                None, PACKAGE, Unknown),
            ("text or unrelated member", "Sources/Core/Consumer.swift",
                DIRECT.replace("return rule.isSatisfiedBy(input)",
                    "// rule.isSatisfiedBy(input)\n    let text = \"rule.isSatisfiedBy(input)\"\n    return other.isSatisfiedBy(input)"),
                None, PACKAGE, Unknown),
            ("untyped argument", "Sources/Core/Consumer.swift",
                DIRECT.replace("let rule", "let inferred = input\n    let rule").replace("isSatisfiedBy(input)", "isSatisfiedBy(inferred)"),
                None, PACKAGE, Unknown),
            ("local type shadow", "Sources/Core/Consumer.swift",
                DIRECT.replace("let rule = Ready()", "typealias Ready = ForeignRule\n    let rule = Ready()"),
                None, PACKAGE, Unknown),
            ("guard binding shadows instance", "Sources/Core/Consumer.swift",
                DIRECT.replace("return rule.isSatisfiedBy", "guard let rule = elsewhere else { return false }\n    return rule.isSatisfiedBy"),
                None, PACKAGE, Unknown),
            ("ambiguous declaration", "Sources/Core/Consumer.swift", DIRECT.to_owned(),
                Some(("Sources/Core/Duplicate.swift", "struct Ready {}")), PACKAGE, Unknown),
            ("other target", "Sources/Other/Consumer.swift", DIRECT.to_owned(), None, PACKAGE, Unknown),
            ("test-only use", "Tests/CoreTests/Consumer.swift", DIRECT.to_owned(), None, PACKAGE, Unknown),
            ("test-only use with test target resources", "Tests/CoreTests/Consumer.swift", DIRECT.to_owned(),
                None, PACKAGE_WITH_TEST_RESOURCES, Unknown),
            ("incomplete target", "Sources/Core/Consumer.swift", DIRECT.to_owned(),
                Some(("Sources/Core/Test.swift", "struct Ready {}")), PACKAGE, Unknown),
            ("incomplete parse", "Sources/Core/Consumer.swift", DIRECT.to_owned(),
                Some(("Sources/Core/Broken.swift", "func {")), PACKAGE, Unknown),
            ("conditional build", "Sources/Core/Consumer.swift", format!("#if FEATURE\n{DIRECT}#endif\n"),
                None, PACKAGE, Unknown),
            ("custom target layout", "Sources/Core/Consumer.swift", DIRECT.to_owned(),
                None, "import PackageDescription\nlet package = Package(name: \"Fixture\", targets: [.target(name: \"Core\", sources: [\"Rule.swift\"])])", Unknown),
            ("custom application resources", "Sources/Core/Consumer.swift", DIRECT.to_owned(),
                None, "import PackageDescription\nlet package = Package(name: \"Fixture\", targets: [.target(name: \"Core\", resources: [.copy(\"Fixtures\")])])", Unknown),
        ];
        for (case, path, consumer, additional, package, expected) in cases {
            let root = tempfile::tempdir().unwrap();
            for (path, source) in [
                Some(("Package.swift", package)),
                Some(("Sources/Core/Rule.swift", RULE)),
                Some((path, consumer.as_str())),
                additional,
            ]
            .into_iter()
            .flatten()
            {
                write(root.path(), path, source);
            }
            let scan = scan_with_scope(root.path(), &[], Some(&scope)).unwrap();
            assert_eq!(
                scan.parse_issues.is_empty(),
                case != "incomplete parse",
                "{case}: {:?}",
                scan.parse_issues
            );
            assert_eq!(scan.specification_liveness.len(), 1, "{case}");
            let result = &scan.specification_liveness[0];
            assert_eq!(result.status, expected, "{case}: {}", result.evidence);
            if expected == Live {
                assert_eq!(
                    result.evidence,
                    "resolved Swift isSatisfiedBy call at Sources/Core/Consumer.swift:3:12 from constructor at Sources/Core/Consumer.swift:2:16"
                );
                assert!(!scan.liveness_review_required);
            }
        }
    }

    const DIRECT: &str = r#"func evaluate(_ input: String) -> Bool {
    let rule = Ready()
    return rule.isSatisfiedBy(input)
}
"#;
    const OVERLOAD: &str = r#"extension Specification {
    func isSatisfiedBy(_ input: Int) -> Bool { input > 0 }
}
"#;

    #[test]
    fn swift_overloads_and_enum_case_shadowing_are_unknown() {
        let cases = [
            (
                "protocol extension and direct call",
                DIRECT.replace("String", "Int"),
                Some(OVERLOAD),
            ),
            (
                "protocol extension and Optional.map",
                OPTIONAL_MAP
                    .replace("String", "Int")
                    .replace("input.isEmpty", "input == 0"),
                Some(OVERLOAD),
            ),
            (
                "enum case shadows the nominal type",
                format!(
                    r#"enum Example {{
                case other, Ready(value: String = "")
                func isSatisfiedBy(_ input: String) -> Bool {{ true }}
                static {DIRECT}
            }}"#
                ),
                None,
            ),
        ];
        for (case, consumer, overload) in cases {
            let root = tempfile::tempdir().unwrap();
            write(root.path(), "Package.swift", PACKAGE);
            write(root.path(), "Sources/Core/Rule.swift", RULE);
            write(root.path(), "Sources/Core/Consumer.swift", &consumer);
            if let Some(overload) = overload {
                write(root.path(), "Sources/Core/Overload.swift", overload);
            }
            let scan = scan_with_scope(root.path(), &[], None).unwrap();
            assert!(
                scan.parse_issues.is_empty(),
                "{case}: {:?}",
                scan.parse_issues
            );
            assert_eq!(scan.specification_liveness.len(), 1, "{case}");
            assert_eq!(scan.specification_liveness[0].status, Unknown, "{case}");
        }
    }

    #[test]
    fn swift_evaluation_requires_one_struct_conformance_and_unambiguous_signature() {
        let cases = [
            ("inherited evaluator overload", RULE.replace("struct Ready: Specification",
                "class Base { func isSatisfiedBy(_ input: Int) -> Bool { true } }\nclass Ready: Base, Specification"),
                DIRECT.replace("String", "Int"), Unknown),
            ("class declaration", RULE.replace("struct Ready", "class Ready"), DIRECT.to_owned(), Unknown),
            ("multiple conformances", RULE.replace(": Specification", ": Specification, Other"),
                DIRECT.to_owned(), Unknown),
            ("marker conformance", RULE.replace(": Specification", ": SpecificationMetricV1"),
                DIRECT.to_owned(), Unknown),
            ("named evaluator parameter", RULE.replace("_ input:", "input:"),
                DIRECT.replace("isSatisfiedBy(input)", "isSatisfiedBy(input: input)"), Unknown),
            ("labeled call to unlabeled evaluator", RULE.to_owned(),
                DIRECT.replace("isSatisfiedBy(input)", "isSatisfiedBy(input: input)"), Unknown),
            ("escaped evaluator overload", RULE.replace("Bool { !input.isEmpty }",
                "Bool { !input.isEmpty }\n    func `isSatisfiedBy`(_ input: Int) -> Bool { true }"),
                DIRECT.to_owned(), Unknown),
            ("single escaped evaluator", RULE.replace("isSatisfiedBy", "`isSatisfiedBy`"),
                DIRECT.replace("isSatisfiedBy", "`isSatisfiedBy`"), Live),
            ("wrong typed argument", RULE.to_owned(), DIRECT.replace("String", "Int"), Unknown),
            ("shadowed argument type", RULE.to_owned(),
                DIRECT.replace("    let rule", "    typealias String = Int\n    let input: String = 3\n    let rule"),
                Unknown),
        ];
        for (case, rule, consumer, expected) in cases {
            let root = tempfile::tempdir().unwrap();
            write(root.path(), "Package.swift", PACKAGE);
            write(root.path(), "Sources/Core/Rule.swift", &rule);
            write(root.path(), "Sources/Core/Consumer.swift", &consumer);
            let scan = scan_with_scope(root.path(), &[], None).unwrap();
            assert!(
                scan.parse_issues.is_empty(),
                "{case}: {:?}",
                scan.parse_issues
            );
            assert_eq!(scan.specification_liveness.len(), 1, "{case}");
            assert_eq!(scan.specification_liveness[0].status, expected, "{case}");
        }
    }

    #[test]
    fn swift_evaluation_requires_a_shared_input_type_identity() {
        let package = PACKAGE.replace(
            r#".target(name: "Core")"#,
            r#".target(name: "Core", dependencies: ["Other"])"#,
        );
        let other = r#"
public protocol Specification {
    associatedtype Input
    func isSatisfiedBy(_ input: Input) -> Bool
}
public extension Specification {
    func isSatisfiedBy(_ input: Int) -> Bool { false }
    func isSatisfiedBy(_ input: Swift.String) -> Bool { false }
}
"#;
        let alias = "fileprivate typealias String = Int";
        let swift_shadow = "fileprivate enum Swift { typealias String = Int }";
        let qualified_rule = RULE.replace("String", "Swift.String");
        let qualified_call = DIRECT.replace("String", "Swift.String");
        let shared_rule = RULE.replace("String", "Context");
        let shared_call = DIRECT.replace("String", "Context");
        for (case, rule, caller, nominal, expected) in [
            (
                "file alias at caller",
                RULE.to_owned(),
                format!("{alias}\n{DIRECT}"),
                "",
                Unknown,
            ),
            (
                "file alias at evaluator",
                format!("{alias}\n{RULE}"),
                DIRECT.to_owned(),
                "",
                Unknown,
            ),
            (
                "unqualified input with wildcard imports",
                RULE.to_owned(),
                DIRECT.to_owned(),
                "",
                Unknown,
            ),
            (
                "qualified Swift input",
                qualified_rule.clone(),
                qualified_call.clone(),
                "",
                Live,
            ),
            (
                "shadowed Swift qualifier at caller",
                qualified_rule.clone(),
                format!("{swift_shadow}\n{qualified_call}"),
                "",
                Unknown,
            ),
            (
                "shadowed Swift qualifier at evaluator",
                format!("{swift_shadow}\n{qualified_rule}"),
                qualified_call,
                "",
                Unknown,
            ),
            (
                "shared target nominal",
                shared_rule.clone(),
                shared_call.clone(),
                "struct Context { let isEmpty: Bool }",
                Live,
            ),
            (
                "file alias shadows shared nominal",
                shared_rule.clone(),
                format!("fileprivate typealias Context = Int\n{shared_call}"),
                "struct Context { let isEmpty: Bool }",
                Unknown,
            ),
            (
                "generic shadows shared nominal",
                shared_rule.clone(),
                shared_call.replace("func evaluate(", "func evaluate<Context>("),
                "struct Context { let isEmpty: Bool }",
                Unknown,
            ),
            (
                "selective import may shadow shared nominal",
                shared_rule,
                format!("import struct Foreign.Context\n{shared_call}"),
                "struct Context { let isEmpty: Bool }",
                Unknown,
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            write(root.path(), "Package.swift", &package);
            write(root.path(), "Sources/Other/Overloads.swift", other);
            write(
                root.path(),
                "Sources/Core/Rule.swift",
                &format!("import Other\n{}", rule.replace("-> Bool", "-> Swift.Bool")),
            );
            write(
                root.path(),
                "Sources/Core/Consumer.swift",
                &format!(
                    "import Other\n{}",
                    caller.replace("-> Bool", "-> Swift.Bool")
                ),
            );
            write(root.path(), "Sources/Core/Context.swift", nominal);
            let scan = scan_with_scope(root.path(), &[], None).unwrap();
            assert!(
                scan.parse_issues.is_empty(),
                "{case}: {:?}",
                scan.parse_issues
            );
            assert_eq!(scan.specification_liveness.len(), 1, "{case}");
            assert_eq!(scan.specification_liveness[0].status, expected, "{case}");
        }
    }

    #[test]
    fn swift_variadic_parameter_cannot_resolve_an_imported_array_evaluator() {
        let root = tempfile::tempdir().unwrap();
        let package = PACKAGE.replace(
            r#".target(name: "Core")"#,
            r#".target(name: "Core", dependencies: ["Other"])"#,
        );
        let other = r#"
public protocol Specification {
    associatedtype Input
    func isSatisfiedBy(_ input: Input) -> Swift.Bool
}
public extension Specification {
    func isSatisfiedBy(_ input: [Swift.String]) -> Swift.Bool { false }
}
"#;
        let rule = RULE
            .replace("String", "Swift.String")
            .replace("-> Bool", "-> Swift.Bool");
        let caller = DIRECT
            .replace("String", "Swift.String...")
            .replace("-> Bool", "-> Swift.Bool");
        write(root.path(), "Package.swift", &package);
        write(root.path(), "Sources/Other/Overload.swift", other);
        write(
            root.path(),
            "Sources/Core/Rule.swift",
            &format!("import Other\n{rule}"),
        );
        write(
            root.path(),
            "Sources/Core/Consumer.swift",
            &format!("import Other\n{caller}"),
        );
        let scan = scan_with_scope(root.path(), &[], None).unwrap();
        assert!(scan.parse_issues.is_empty(), "{:?}", scan.parse_issues);
        assert_eq!(scan.specification_liveness.len(), 1);
        assert_eq!(scan.specification_liveness[0].status, Unknown);
    }

    #[test]
    fn swift_input_annotations_require_a_plain_type_on_both_sides() {
        let local = DIRECT
            .replace("let rule", "let value: String = input\n    let rule")
            .replace("isSatisfiedBy(input)", "isSatisfiedBy(value)");
        for (case, rule, caller, expected) in [
            ("plain typed local", RULE.to_owned(), local.clone(), Live),
            (
                "implicitly unwrapped typed local",
                RULE.to_owned(),
                local.replace("value: String", "value: String!"),
                Unknown,
            ),
            (
                "modified caller parameter",
                RULE.to_owned(),
                DIRECT.replace(": String", ": inout String"),
                Unknown,
            ),
            (
                "variadic evaluator parameter",
                RULE.replace(": String", ": String..."),
                DIRECT.to_owned(),
                Unknown,
            ),
            (
                "implicitly unwrapped evaluator parameter",
                RULE.replace(": String", ": String!"),
                DIRECT.to_owned(),
                Unknown,
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            write(root.path(), "Package.swift", PACKAGE);
            write(root.path(), "Sources/Core/Rule.swift", &rule);
            write(root.path(), "Sources/Core/Consumer.swift", &caller);
            let scan = scan_with_scope(root.path(), &[], None).unwrap();
            assert!(
                scan.parse_issues.is_empty(),
                "{case}: {:?}",
                scan.parse_issues
            );
            assert_eq!(scan.specification_liveness.len(), 1, "{case}");
            assert_eq!(scan.specification_liveness[0].status, expected, "{case}");
        }
    }

    #[test]
    fn swift_evaluator_requires_a_standard_bool_context() {
        let package = PACKAGE.replace(
            r#".target(name: "Core")"#,
            r#".target(name: "Core", dependencies: ["Other"])"#,
        );
        let other = r#"
public protocol Specification {
    associatedtype Input
    func isSatisfiedBy(_ input: Input) -> Swift.Bool
}
public extension Specification {
    func isSatisfiedBy(_ input: Swift.String) -> Int { 0 }
}
"#;
        let rule = RULE
            .replace("String", "Swift.String")
            .replace("-> Bool", "-> Swift.Bool");
        let caller = DIRECT
            .replace("String", "Swift.String")
            .replace("-> Bool", "-> Swift.Bool");
        for (case, rule, consumer, expected) in [
            ("native Bool return", rule.clone(), caller.clone(), Live),
            (
                "plain if condition",
                rule.clone(),
                caller.replace(
                    "return rule.isSatisfiedBy(input)",
                    "if rule.isSatisfiedBy(input) { return true }; return false",
                ),
                Live,
            ),
            (
                "ternary condition",
                rule.clone(),
                caller.replace("Swift.Bool", "Int").replace(
                    "return rule.isSatisfiedBy(input)",
                    "return rule.isSatisfiedBy(input) ? 1 : 0",
                ),
                Live,
            ),
            (
                "overload selected by return type",
                rule.clone(),
                caller.replace("Swift.Bool", "Int"),
                Unknown,
            ),
            (
                "overload hidden in a return call argument",
                rule.clone(),
                caller.replace(
                    "return rule.isSatisfiedBy(input)",
                    "return acceptsInt(rule.isSatisfiedBy(input))",
                ),
                Unknown,
            ),
            (
                "shadowed Bool in return",
                rule.clone(),
                format!(
                    "fileprivate typealias Bool = Int\n{}",
                    caller.replace("Swift.Bool", "Bool")
                ),
                Unknown,
            ),
            (
                "shadowed Bool in evaluator",
                format!(
                    "fileprivate typealias Bool = Int\n{}",
                    rule.replace("Swift.Bool", "Bool")
                ),
                caller,
                Unknown,
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            write(root.path(), "Package.swift", &package);
            write(root.path(), "Sources/Other/Overload.swift", other);
            write(
                root.path(),
                "Sources/Core/Rule.swift",
                &format!("import Other\n{rule}"),
            );
            write(
                root.path(),
                "Sources/Core/Consumer.swift",
                &format!("import Other\n{consumer}"),
            );
            let scan = scan_with_scope(root.path(), &[], None).unwrap();
            assert!(
                scan.parse_issues.is_empty(),
                "{case}: {:?}",
                scan.parse_issues
            );
            assert_eq!(scan.specification_liveness.len(), 1, "{case}");
            assert_eq!(scan.specification_liveness[0].status, expected, "{case}");
        }
    }

    #[test]
    fn swift_liveness_requires_a_synthesized_nonfailable_initializer() {
        let cases = [
            ("synthesized", RULE.to_owned(), None, Live),
            (
                "static member",
                RULE.replace("    func", "    static let count = 0\n    func"),
                None,
                Live,
            ),
            (
                "failable",
                RULE.replace("    func", "    init?() { return nil }\n    func"),
                None,
                Unknown,
            ),
            (
                "implicitly unwrapped failable",
                RULE.replace("    func", "    init!() { return nil }\n    func"),
                None,
                Unknown,
            ),
            (
                "explicit nonfailable",
                RULE.replace("    func", "    init() {}\n    func"),
                None,
                Unknown,
            ),
            (
                "overload with a default",
                RULE.replace(
                    "    func",
                    "    init?(enabled: Bool = true) { return nil }\n    func",
                ),
                None,
                Unknown,
            ),
            (
                "unavailable initializer",
                RULE.replace(
                    "    func",
                    "    @available(*, unavailable) init() {}\n    func",
                ),
                None,
                Unknown,
            ),
            (
                "instance storage",
                RULE.replace("    func", "    let token: String\n    func"),
                None,
                Unknown,
            ),
            (
                "conditional extension initializer",
                RULE.to_owned(),
                Some(
                    "extension Ready {\n#if FEATURE\n    init?(flag: Bool = true) { return nil }\n#endif\n}",
                ),
                Unknown,
            ),
            (
                "aliased extension initializer",
                RULE.to_owned(),
                Some(
                    "typealias Alias = Ready\nextension Alias { init?(flag: Bool = true) { return nil } }",
                ),
                Unknown,
            ),
            (
                "extension of the nominal type",
                RULE.to_owned(),
                Some("extension Ready { static func helper() {} }"),
                Unknown,
            ),
            (
                "attached macro",
                RULE.replace("struct Ready", "@AddsInitializer struct Ready"),
                None,
                Unknown,
            ),
            (
                "freestanding macro",
                RULE.to_owned(),
                Some("#addsInitializer()"),
                Unknown,
            ),
            (
                "constructor name shadow",
                RULE.to_owned(),
                Some("func Ready(value: Int = 0) -> Other { Other() }"),
                Unknown,
            ),
        ];
        for (case, rule, additional, expected) in cases {
            let root = tempfile::tempdir().unwrap();
            write(root.path(), "Package.swift", PACKAGE);
            write(root.path(), "Sources/Core/Rule.swift", &rule);
            write(root.path(), "Sources/Core/Consumer.swift", DIRECT);
            if let Some(additional) = additional {
                write(root.path(), "Sources/Core/Additional.swift", additional);
            }
            let scan = scan_with_scope(root.path(), &[], None).unwrap();
            assert!(
                scan.parse_issues.is_empty(),
                "{case}: {:?}",
                scan.parse_issues
            );
            assert_eq!(scan.specification_liveness.len(), 1, "{case}");
            assert_eq!(scan.specification_liveness[0].status, expected, "{case}");
        }
    }

    #[test]
    fn swift_failable_initializer_cannot_resolve_an_imported_optional_evaluator() {
        let root = tempfile::tempdir().unwrap();
        let rule = RULE
            .replace("String", "Swift.String")
            .replace("-> Bool", "-> Swift.Bool");
        let call = DIRECT
            .replace("String", "Swift.String")
            .replace("-> Bool", "-> Swift.Bool");
        let package = PACKAGE.replace(
            r#".target(name: "Core")"#,
            r#".target(name: "Core", dependencies: ["Other"])"#,
        );
        write(root.path(), "Package.swift", &package);
        write(
            root.path(),
            "Sources/Other/OptionalEvaluator.swift",
            "extension Optional { public func isSatisfiedBy(_ input: String) -> Bool { false } }",
        );
        write(
            root.path(),
            "Sources/Core/Rule.swift",
            &rule.replace("    func", "    init?() { return nil }\n    func"),
        );
        write(
            root.path(),
            "Sources/Core/Consumer.swift",
            &format!("import Other\n{call}"),
        );
        let scan = scan_with_scope(root.path(), &[], None).unwrap();
        assert!(scan.parse_issues.is_empty(), "{:?}", scan.parse_issues);
        assert_eq!(scan.specification_liveness.len(), 1);
        assert_eq!(scan.specification_liveness[0].status, Unknown);
    }

    #[test]
    fn swift_higher_order_method_references_are_unknown_even_with_typed_receivers() {
        let filter = r#"func evaluate(_ input: [String]) -> [Int] {
    let contexts: [String] = input
    let rule = Ready()
    return contexts.filter(rule.isSatisfiedBy).map(\.count)
}
"#;
        let imported_overloads = r#"
extension Optional where Wrapped == String {
    public func map(_ transform: (String) -> Bool) -> Bool? { false }
}
extension Array where Element == String {
    public func filter(_ predicate: (String) -> Bool) -> [String] { [] }
}
"#;
        for (case, source) in [("Optional.map", OPTIONAL_MAP), ("Array.filter", filter)] {
            for imported in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let package = if imported {
                    PACKAGE.replace(
                        r#".target(name: "Core")"#,
                        r#".target(name: "Core", dependencies: ["Other"])"#,
                    )
                } else {
                    PACKAGE.to_owned()
                };
                let consumer = if imported {
                    write(
                        root.path(),
                        "Sources/Other/Overloads.swift",
                        imported_overloads,
                    );
                    format!("import Other\n{source}")
                } else {
                    source.to_owned()
                };
                write(root.path(), "Package.swift", &package);
                write(root.path(), "Sources/Core/Rule.swift", RULE);
                write(root.path(), "Sources/Core/Consumer.swift", &consumer);
                let scan = scan_with_scope(root.path(), &[], None).unwrap();
                assert!(
                    scan.parse_issues.is_empty(),
                    "{case}: {:?}",
                    scan.parse_issues
                );
                let result = &scan.specification_liveness[0];
                assert_eq!(
                    result.status, Unknown,
                    "{case}, imported={imported}: {}",
                    result.evidence
                );
            }
        }
    }

    #[test]
    fn swift_ownership_checks_files_ignored_by_the_source_walker() {
        for (ignore, hidden) in [
            (".ignore", "Package@swift-6.0.swift"),
            (".ignore", "Sources/Core/Overload.swift"),
            (".gitignore", "Package@swift-6.0.swift"),
            (".gitignore", "Sources/Core/Overload.swift"),
        ] {
            let root = tempfile::tempdir().unwrap();
            if ignore == ".gitignore" {
                fs::create_dir(root.path().join(".git")).unwrap();
            }
            write(root.path(), "Package.swift", PACKAGE);
            write(root.path(), "Sources/Core/Rule.swift", RULE);
            write(root.path(), "Sources/Core/Consumer.swift", DIRECT);
            write(root.path(), hidden, "ignored; its contents need not parse");
            write(root.path(), ignore, hidden);
            let scan = scan_with_scope(root.path(), &[], None).unwrap();
            assert_eq!(scan.application_files, 3, "{ignore}: {hidden}");
            assert!(scan.parse_issues.is_empty());
            assert_eq!(
                scan.specification_liveness[0].status, Unknown,
                "{ignore}: {hidden}"
            );
        }
    }

    #[test]
    fn swift_resource_or_exclusion_labels_prevent_conventional_ownership() {
        for option in [
            r#"resources: [.copy("Examples")]"#,
            r#"resources: [.process("Examples")]"#,
            r#"exclude: ["Examples"]"#,
            r#"`exclude`: ["Examples"]"#,
        ] {
            let root = tempfile::tempdir().unwrap();
            write(
                root.path(),
                "Package.swift",
                &PACKAGE.replace(
                    r#".target(name: "Core")"#,
                    &format!(r#".target(name: "Core", {option})"#),
                ),
            );
            write(root.path(), "Sources/Core/Rule.swift", RULE);
            write(root.path(), "Sources/Core/Examples/Consumer.swift", DIRECT);
            let scan = scan_with_scope(root.path(), &[], None).unwrap();
            assert!(
                scan.parse_issues.is_empty(),
                "{option}: {:?}",
                scan.parse_issues
            );
            assert_eq!(scan.specification_liveness[0].status, Unknown, "{option}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn swift_symlink_in_target_prevents_ownership_confirmation() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(root.path(), "Package.swift", PACKAGE);
        write(root.path(), "Sources/Core/Rule.swift", RULE);
        write(root.path(), "Sources/Core/Consumer.swift", DIRECT);
        std::os::unix::fs::symlink(outside.path(), root.path().join("Sources/Core/External"))
            .unwrap();
        let scan = scan_with_scope(root.path(), &[], None).unwrap();
        assert!(scan.parse_issues.is_empty());
        assert_eq!(scan.specification_liveness[0].status, Unknown);
    }
}
