use std::collections::{HashMap, HashSet};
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
    pub(super) fn new(sources: &'a [SwiftSource], inventory: &[String]) -> Self {
        let mut targets = Vec::new();
        for manifest in sources {
            let Some(package) = package_prefix(&manifest.path) else {
                continue;
            };
            if inventory.iter().any(|path| {
                path.strip_prefix(package)
                    .is_some_and(|path| path.starts_with("Package@") && !path.contains('/'))
            }) {
                continue;
            }
            for name in default_targets(manifest).unwrap_or_default() {
                let directory = format!("{package}Sources/{name}/");
                let target = sources
                    .iter()
                    .filter(|source| source.path.starts_with(&directory))
                    .collect::<Vec<_>>();
                if !target.is_empty()
                    && inventory
                        .iter()
                        .filter(|path| path.starts_with(&directory))
                        .all(|path| {
                            package_prefix(path).is_none()
                                && target.iter().any(|source| &source.path == path)
                        })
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
                && matches!(
                    node.child_by_field_name("declaration_kind")
                        .map(|node| node.kind()),
                    Some("struct" | "class")
                )
                && field_text(*node, "name", bytes) == Some(&definition.name)
        })?;
        if has_build_directive(root, bytes)
            || children(declaration).any(|node| {
                node.kind() == "type_parameters"
                    || node.kind() == "attribute"
                    || (node.kind() == "modifiers"
                        && children(node).any(|modifier| modifier.kind() == "attribute"))
            })
            || !has_evaluator(declaration, bytes)
        {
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
                    || is_competing_extension(node, source_bytes, &definition.name, "isSatisfiedBy")
            }) {
                return None;
            }
        }

        let optional_map_overload = target.iter().any(|source| {
            any_node(source.tree.root_node(), |node| {
                is_competing_extension(node, source.source.as_bytes(), "Optional", "map")
            })
        });
        for source in target {
            if !source.source.contains(&definition.name)
                || has_build_directive(source.tree.root_node(), source.source.as_bytes())
                || (source.path != definition.path && is_file_private(declaration, bytes))
            {
                continue;
            }
            let mut evidence = None;
            any_node(source.tree.root_node(), |node| {
                if !is_top_level_function(node) {
                    return false;
                }
                evidence = find_evaluation(
                    node,
                    source.source.as_bytes(),
                    &definition.name,
                    optional_map_overload,
                );
                evidence.is_some()
            });
            if let Some((constructor, application, operation)) = evidence {
                let construct = constructor.start_position();
                let apply = application.start_position();
                return Some(format!(
                    "resolved Swift {operation} at {}:{}:{} from constructor at {}:{}:{}",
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
        if children(arguments).any(|argument| {
            matches!(
                field_text(argument, "name", source),
                Some("path" | "sources" | "exclude" | "plugins")
            )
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
        if !seen.insert(name) {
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

fn has_evaluator(node: Node<'_>, source: &[u8]) -> bool {
    let Some(body) = node.child_by_field_name("body") else {
        return false;
    };
    let methods = children(body)
        .filter(|member| field_text(*member, "name", source) == Some("isSatisfiedBy"))
        .collect::<Vec<_>>();
    let [method] = methods.as_slice() else {
        return false;
    };
    method.kind() == "function_declaration"
        && method.child_by_field_name("body").is_some()
        && children(*method)
            .filter(|child| child.kind() == "parameter")
            .count()
            == 1
        && !is_file_private(*method, source)
        && !children(*method).any(|node| {
            node.kind() == "type_parameters"
                || (node.kind() == "modifiers"
                    && children(node)
                        .any(|modifier| matches!(text(modifier, source), "static" | "class")))
        })
}

fn is_competing_extension(node: Node<'_>, source: &[u8], name: &str, member: &str) -> bool {
    node.kind() == "class_declaration"
        && field_text(node, "declaration_kind", source) == Some("extension")
        && node.child_by_field_name("name").is_some_and(|target| {
            children(target)
                .filter(|node| node.kind() == "type_identifier")
                .last()
                .is_some_and(|node| identifier(node, source) == name)
        })
        && node.child_by_field_name("body").is_some_and(|body| {
            children(body).any(|node| field_text(node, "name", source) == Some(member))
        })
}

fn find_evaluation<'tree>(
    function: Node<'tree>,
    source: &[u8],
    type_name: &str,
    optional_map_overload: bool,
) -> Option<(Node<'tree>, Node<'tree>, &'static str)> {
    let statements = child(function.child_by_field_name("body")?, "statements")?;
    let mut optional_bindings = children(function)
        .filter(|node| node.kind() == "parameter" && child(*node, "optional_type").is_some())
        .filter_map(|node| node.child_by_field_name("name"))
        .filter(|node| node.kind() == "simple_identifier")
        .map(|node| identifier(node, source))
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
                    optional_bindings.remove(name);
                }
                false
            });
        }
        // Never follow captured bindings or descend into a second lexical scope.
        if let Some(evidence) = find_call(
            statement,
            source,
            &rules,
            &optional_bindings,
            optional_map_overload,
        ) {
            return Some(evidence);
        }
        if let Some(name) = simple_binding(statement, source)
            && child(statement, "type_annotation")
                .is_some_and(|annotation| child(annotation, "optional_type").is_some())
        {
            optional_bindings.insert(name);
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

fn find_call<'tree>(
    node: Node<'tree>,
    source: &[u8],
    rules: &HashMap<&str, Node<'tree>>,
    optional_bindings: &HashSet<&str>,
    optional_map_overload: bool,
) -> Option<(Node<'tree>, Node<'tree>, &'static str)> {
    if let Some((callee, arguments)) = call_parts(node) {
        let args = children(arguments).collect::<Vec<_>>();
        if let [argument] = args.as_slice()
            && argument.kind() == "value_argument"
        {
            if let Some(constructor) = member_target(callee, "isSatisfiedBy", source)
                .and_then(|receiver| rules.get(receiver))
            {
                return Some((*constructor, node, "isSatisfiedBy call"));
            }
            if !optional_map_overload
                && argument.child_by_field_name("name").is_none()
                && member_target(callee, "map", source)
                    .is_some_and(|receiver| optional_bindings.contains(receiver))
                && let Some(constructor) = argument
                    .child_by_field_name("value")
                    .and_then(|value| member_target(value, "isSatisfiedBy", source))
                    .and_then(|receiver| rules.get(receiver))
            {
                return Some((*constructor, node, "Optional.map"));
            }
        }
    }
    let inspect = |child| {
        find_call(
            child,
            source,
            rules,
            optional_bindings,
            optional_map_overload,
        )
    };
    // Only traverse evaluation expressions in the current lexical scope.
    match node.kind() {
        "if_statement"
            if !children(node)
                .any(|child| matches!(child.kind(), "value_binding_pattern" | "pattern")) =>
        {
            node.children_by_field_name("condition", &mut node.walk())
                .find_map(inspect)
        }
        "call_expression"
        | "call_suffix"
        | "control_transfer_statement"
        | "conjunction_expression"
        | "disjunction_expression"
        | "equality_expression"
        | "nil_coalescing_expression"
        | "prefix_expression"
        | "ternary_expression"
        | "tuple_expression"
        | "value_argument"
        | "value_arguments" => children(node).find_map(inspect),
        "property_declaration" => node.child_by_field_name("value").and_then(inspect),
        _ => None,
    }
}

fn member_target<'a>(node: Node<'_>, member: &str, source: &'a [u8]) -> Option<&'a str> {
    if node.kind() != "navigation_expression" || node.child_count() != 2 {
        return None;
    }
    let target = node.child_by_field_name("target")?;
    let suffix = node.child_by_field_name("suffix")?;
    (target.kind() == "simple_identifier" && field_text(suffix, "suffix", source) == Some(member))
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
    const RULE: &str = r#"
struct Ready: Specification {
    func isSatisfiedBy(_ input: String) -> Bool { !input.isEmpty }
}
"#;
    const CONSUMER: &str = r#"func evaluate(_ input: String) -> Bool {
    let effective: String?
    if input.isEmpty { effective = nil } else { effective = input }
    let rule = Ready()
    return effective.map(rule.isSatisfiedBy) == true
}
"#;

    #[test]
    fn swift_optional_map_liveness_requires_resolved_application_evidence() {
        let scope = ScopeManifest::parse(
            "schema_version=1\n[[source_sets]]\nrole='application'\npaths=['.']\n\
             [[source_sets]]\nrole='test'\npaths=['Tests', 'Sources/Core/Test.swift']",
        )
        .unwrap();
        let cases = [
            ("resolved", "Sources/Core/Consumer.swift", CONSUMER.to_owned(), None, PACKAGE, Live),
            ("only construction", "Sources/Core/Consumer.swift",
                CONSUMER.replace("return effective.map(rule.isSatisfiedBy) == true", "return true"),
                None, PACKAGE, Unknown),
            ("text or unrelated member", "Sources/Core/Consumer.swift",
                CONSUMER.replace("return effective.map(rule.isSatisfiedBy) == true",
                    "// effective.map(rule.isSatisfiedBy)\n    let text = \"effective.map(rule.isSatisfiedBy)\"\n    return input.map(other.isSatisfiedBy) == true"),
                None, PACKAGE, Unknown),
            ("non-optional receiver", "Sources/Core/Consumer.swift",
                CONSUMER.replace("effective.map", "input.map"), None, PACKAGE, Unknown),
            ("local type shadow", "Sources/Core/Consumer.swift",
                CONSUMER.replace("let rule = Ready()", "typealias Ready = ForeignRule\n    let rule = Ready()"),
                None, PACKAGE, Unknown),
            ("guard binding shadows instance", "Sources/Core/Consumer.swift",
                CONSUMER.replace("return effective.map", "guard let rule = elsewhere else { return false }\n    return effective.map"),
                None, PACKAGE, Unknown),
            ("ambiguous declaration", "Sources/Core/Consumer.swift", CONSUMER.to_owned(),
                Some(("Sources/Core/Duplicate.swift", "struct Ready {}")), PACKAGE, Unknown),
            ("other target", "Sources/Other/Consumer.swift", CONSUMER.to_owned(), None, PACKAGE, Unknown),
            ("test-only use", "Tests/CoreTests/Consumer.swift", CONSUMER.to_owned(), None, PACKAGE, Unknown),
            ("incomplete target", "Sources/Core/Consumer.swift", CONSUMER.to_owned(),
                Some(("Sources/Core/Test.swift", "struct Ready {}")), PACKAGE, Unknown),
            ("incomplete parse", "Sources/Core/Consumer.swift", CONSUMER.to_owned(),
                Some(("Sources/Core/Broken.swift", "func {")), PACKAGE, Unknown),
            ("conditional build", "Sources/Core/Consumer.swift", format!("#if FEATURE\n{CONSUMER}#endif\n"),
                None, PACKAGE, Unknown),
            ("custom target layout", "Sources/Core/Consumer.swift", CONSUMER.to_owned(),
                None, "import PackageDescription\nlet package = Package(name: \"Fixture\", targets: [.target(name: \"Core\", sources: [\"Rule.swift\"])])", Unknown),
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
                let path = root.path().join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, source).unwrap();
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
                    "resolved Swift Optional.map at Sources/Core/Consumer.swift:5:12 from constructor at Sources/Core/Consumer.swift:4:16"
                );
                assert!(!scan.liveness_review_required);
            }
        }
    }
}
