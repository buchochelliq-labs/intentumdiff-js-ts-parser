//! JavaScript / TypeScript parser plugin - full-parse mode.
//!
//! Handles `.js`, `.mjs`, `.cjs`, `.jsx`, `.ts`, `.mts`, `.cts`, `.tsx` files.
//! Parses source with tree-sitter-javascript or tree-sitter-typescript directly.
//! This plugin walks the CST and emits a
//! SemanticNode tree focused on semantically meaningful constructs.
//!
//! Grammar IDs returned by `detect_language`:
//!   javascript — .js / .mjs / .cjs / .jsx
//!   typescript — .ts / .mts / .cts
//!   tsx        — .tsx

use intentumdiff_plugin_sdk::{
    cst::CstNode,
    hash::structural_hash_with_memo,
    tree::{NodeFacts, SemanticNode, SemanticNodeBuilder},
};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}
struct JsTsParser;

// ---------------------------------------------------------------------------
// Trivia node types to strip
// ---------------------------------------------------------------------------
const TRIVIA: &[&str] = &[
    "comment",
    "line_comment",
    "block_comment",
    "html_comment",
    "whitespace",
    "automatic_semicolon",
];

// ---------------------------------------------------------------------------
// Semantic node types to preserve (JavaScript + TypeScript)
// ---------------------------------------------------------------------------
const SEMANTIC_TYPES: &[&str] = &[
    // Root
    "program",
    // Functions
    "function_declaration",
    "function",
    "arrow_function",
    "generator_function_declaration",
    "generator_function",
    // `async` variants (see `async_variant_of`). tree-sitter encodes `async` as an
    // ANONYMOUS keyword token, so a distinct node type is the only way async-ness
    // survives into the tree. Each variant is listed here exactly when its non-async
    // counterpart above is, so async code keeps its counterpart's shape.
    "async_function_declaration",
    "async_function",
    "async_arrow_function",
    "async_generator_function_declaration",
    "async_generator_function",
    "formal_parameters",
    "required_parameter",
    "optional_parameter",
    // Classes
    "class_declaration",
    "class",
    "abstract_class_declaration",
    "method_definition",
    "async_method_definition",
    "field_definition",
    // Variables
    "variable_declaration",
    "lexical_declaration",
    "variable_declarator",
    // Imports / exports
    "import_statement",
    "export_statement",
    "export_default_declaration",
    // Control flow
    "expression_statement",
    "return_statement",
    "if_statement",
    "else_clause",
    "for_statement",
    "for_in_statement",
    "for_of_statement",
    "while_statement",
    "do_statement",
    "try_statement",
    "catch_clause",
    "finally_clause",
    "throw_statement",
    "switch_statement",
    "switch_case",
    "switch_default",
    "break_statement",
    "continue_statement",
    "labeled_statement",
    "with_statement",
    "debugger_statement",
    // Expressions
    "assignment_expression",
    "augmented_assignment_expression",
    "binary_expression",
    "call_expression",
    "member_expression",
    "parenthesized_expression",
    "string",
    "template_string",
    "unary_expression",
    "new_expression",
    "await_expression",
    "yield_expression",
    "ternary_expression",
    // TypeScript declarations
    "interface_declaration",
    "type_alias_declaration",
    "enum_declaration",
    "abstract_method_signature",
    "method_signature",
    "property_signature",
    "index_signature",
    "construct_signature",
    "call_signature",
    "module",
    "namespace_export",
    "import_alias",
    "ambient_declaration",
    // Identifiers and literals stay in the CST for labels/hashes, but are not
    // emitted as standalone semantic nodes. Keeping them as leaf changes made
    // tiny TypeScript files produce oversized semantic graphs and burn fuel
    // without adding useful review intent.
    // Destructuring / patterns
    "object_pattern",
    "array_pattern",
    "rest_pattern",
    "object",
    "array",
    "spread_element",
    "pair",
    "shorthand_property_identifier",
    // TypeScript type nodes
    "type_annotation",
    "predefined_type",
    "literal_type",
    "union_type",
    "intersection_type",
    "array_type",
    "tuple_type",
    "object_type",
    "function_type",
    "constructor_type",
    "type_query",
    "index_type_query",
    "lookup_type",
    "conditional_type",
    "infer_type",
    "mapped_type_clause",
    "template_literal_type",
    "generic_type",
    "type_parameters",
    "type_arguments",
    "as_expression",
    "satisfies_expression",
    "non_null_expression",
    "type_assertion",
    "readonly_type",
    // Decorators
    "decorator",
    // Modern syntax (ES2022 + TS 5.x)
    "using_declaration",
    "await_using_declaration",
    "class_static_block",
    // JSX
    "jsx_element",
    "jsx_self_closing_element",
    "jsx_opening_element",
    "jsx_closing_element",
    "jsx_attribute",
    "jsx_expression",
    // Import / export granularity
    "import_specifier",
    "namespace_import",
    "named_imports",
    "export_specifier",
];

fn is_semantic(node_type: &str) -> bool {
    SEMANTIC_TYPES.contains(&node_type)
}

fn is_signature_name_leaf(node_type: &str) -> bool {
    matches!(
        node_type,
        "identifier"
            | "property_identifier"
            | "private_property_identifier"
            | "shorthand_property_identifier"
            | "type_identifier"
            | "statement_identifier"
    )
}

fn is_literal_evidence_leaf(node_type: &str) -> bool {
    matches!(
        node_type,
        // JSX text is actual rendered content, not formatting trivia. Omitting it
        // erases <span>Alice</span> -> <span>AliceX</span> edits before Rust
        // matching, which falsely certifies them as IGNORED_STYLE (#6).
        "string" | "string_fragment" | "template_string" | "number" | "regex" | "jsx_text"
            // Keyword literals are values, not names: `disabled={true}` ->
            // `disabled={false}` flips a button's interaction state. Without a
            // leaf the only evidence was the enclosing node's hash, so the
            // review could not say which value changed (#9).
            | "true" | "false" | "null" | "undefined"
    )
}

fn is_signature_context(node_type: &str) -> bool {
    matches!(
        node_type,
        "formal_parameters"
            | "required_parameter"
            | "optional_parameter"
            | "rest_pattern"
            | "pair_pattern"
            | "object_pattern"
            | "array_pattern"
            | "type_annotation"
            | "type_parameters"
            | "type_arguments"
    )
}

fn is_review_name_context(node_type: &str) -> bool {
    is_signature_context(node_type)
        || matches!(
            node_type,
            "member_expression"
                | "call_expression"
                | "binary_expression"
                | "object"
                | "pair"
                | "parenthesized_expression"
                | "unary_expression"
                | "for_in_statement"
                | "for_of_statement"
                | "lexical_declaration"
                | "variable_declaration"
                | "variable_declarator"
        )
}

/// Extract a human-readable label from a CST node.
fn leaf_text(node: &CstNode) -> String {
    if node.node_type == UNNAMED_TOKENS {
        return String::new();
    }
    if node.is_leaf() {
        return node.text_or_empty().to_string();
    }
    node.children
        .iter()
        .map(leaf_text)
        .collect::<Vec<String>>()
        .join("")
}

fn label_for(node: &CstNode) -> String {
    if node.is_leaf() {
        return node.text_or_empty().to_string();
    }

    match node.node_type.as_str() {
        "string" | "template_string" => {
            let text = leaf_text(node);
            if !text.is_empty() {
                return text;
            }
        }
        // Named declarations: first identifier child is the name
        "function_declaration"
        | "async_function_declaration"
        | "generator_function_declaration"
        | "async_generator_function_declaration"
        | "class_declaration"
        | "abstract_class_declaration"
        | "interface_declaration"
        | "type_alias_declaration"
        | "enum_declaration"
        | "module" => {
            for child in &node.children {
                if child.node_type == "identifier" || child.node_type == "type_identifier" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        // Methods and field definitions
        "method_definition"
        | "async_method_definition"
        | "field_definition"
        | "method_signature"
        | "property_signature"
        | "abstract_method_signature" => {
            for child in &node.children {
                if matches!(
                    child.node_type.as_str(),
                    "property_identifier"
                        | "identifier"
                        | "string"
                        | "computed_property_name"
                        | "private_property_identifier"
                ) {
                    return child.text_or_empty().to_string();
                }
            }
        }
        // Variable declarator: first identifier is the variable name
        "variable_declarator" => {
            for child in &node.children {
                if child.node_type == "identifier" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        "member_expression" => {
            let parts: Vec<&str> = node
                .children
                .iter()
                .filter_map(|child| {
                    if is_signature_name_leaf(&child.node_type) {
                        let text = child.text_or_empty();
                        if text.is_empty() {
                            None
                        } else {
                            Some(text)
                        }
                    } else {
                        None
                    }
                })
                .collect();
            if !parts.is_empty() {
                return parts.join(".");
            }
        }
        "formal_parameters" => {
            let names: Vec<String> = node
                .children
                .iter()
                .filter(|child| !TRIVIA.contains(&child.node_type.as_str()))
                .filter_map(|child| {
                    let label = label_for(child);
                    if label.is_empty() || label == child.node_type {
                        None
                    } else {
                        Some(label)
                    }
                })
                .collect();
            if !names.is_empty() {
                return names.join(", ");
            }
        }
        "required_parameter" | "optional_parameter" | "rest_pattern" => {
            for child in &node.children {
                if is_signature_name_leaf(&child.node_type) {
                    return child.text_or_empty().to_string();
                }
            }
        }
        // Import statement: use the module path string as label
        "import_statement" => {
            for child in &node.children {
                if child.node_type == "string" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        "export_statement" | "export_default_declaration" => {
            for child in &node.children {
                if matches!(
                    child.node_type.as_str(),
                    "function_declaration"
                        | "async_function_declaration"
                        | "generator_function_declaration"
                        | "async_generator_function_declaration"
                        | "class_declaration"
                        | "abstract_class_declaration"
                        | "interface_declaration"
                        | "type_alias_declaration"
                        | "enum_declaration"
                        | "variable_declaration"
                        | "lexical_declaration"
                        | "variable_declarator"
                ) {
                    return label_for(child);
                }
            }
        }
        // Decorators: extract the decorator name (e.g. @Injectable → "Injectable")
        "decorator" => {
            for child in &node.children {
                if child.node_type == "identifier" {
                    return child.text_or_empty().to_string();
                }
                // @decorator(args) — call_expression whose function is the name
                if child.node_type == "call_expression" {
                    for inner in &child.children {
                        if inner.node_type == "identifier" || inner.node_type == "member_expression"
                        {
                            return inner.text_or_empty().to_string();
                        }
                    }
                }
            }
        }
        // JSX attribute: the prop name is its identity (`disabled`, `aria:label`);
        // the value stays in child evidence so a value edit is a modification of
        // the same prop rather than an anonymous `jsx_attribute` swap (#9).
        "jsx_attribute" => {
            for child in &node.children {
                match child.node_type.as_str() {
                    "property_identifier" => return child.text_or_empty().to_string(),
                    // `xlink:href`: the `:` token is anonymous and not in the CST.
                    "jsx_namespace_name" => {
                        return child
                            .children
                            .iter()
                            .map(|part| part.text_or_empty())
                            .collect::<Vec<_>>()
                            .join(":");
                    }
                    _ => {}
                }
            }
        }
        // JSX: extract the tag/component name
        "jsx_opening_element" | "jsx_self_closing_element" => {
            for child in &node.children {
                if matches!(
                    child.node_type.as_str(),
                    "identifier" | "member_expression" | "nested_identifier"
                ) {
                    return child.text_or_empty().to_string();
                }
            }
        }
        // import { foo as bar } — label is the imported name
        "import_specifier" | "export_specifier" => {
            for child in &node.children {
                if child.node_type == "identifier" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        // import * as ns — label is the alias identifier
        "namespace_import" => {
            for child in &node.children {
                if child.node_type == "identifier" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        // using x = expr  /  await using x = expr (TS 5.2+)
        "using_declaration" | "await_using_declaration" => {
            for child in &node.children {
                if child.node_type == "variable_declarator" {
                    for inner in &child.children {
                        if inner.node_type == "identifier" {
                            return inner.text_or_empty().to_string();
                        }
                    }
                }
                if child.node_type == "identifier" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        _ => {}
    }

    // Generic fallback: first identifier child
    for child in &node.children {
        if child.node_type == "identifier" {
            return child.text_or_empty().to_string();
        }
    }
    node.node_type.clone()
}

fn is_class_like(node_type: &str) -> bool {
    matches!(
        node_type,
        "class_declaration" | "class" | "abstract_class_declaration" | "interface_declaration"
    )
}

fn is_method_like(node_type: &str) -> bool {
    matches!(
        node_type,
        "function_declaration"
            | "function"
            | "arrow_function"
            | "generator_function_declaration"
            | "generator_function"
            | "method_definition"
            | "method_signature"
            | "abstract_method_signature"
    ) || is_async_node_type(node_type)
}

/// The node types minted by [`async_variant_of`]. Kept in one place so every vocabulary
/// that asks "is this a function?" answers the same for `async f` as it does for `f`.
fn is_async_node_type(node_type: &str) -> bool {
    matches!(
        node_type,
        "async_function_declaration"
            | "async_function"
            | "async_function_expression"
            | "async_arrow_function"
            | "async_generator_function_declaration"
            | "async_generator_function"
            | "async_method_definition"
    )
}

fn convert(
    node: &CstNode,
    id_prefix: &str,
    parent_class: Option<&str>,
    parent_semantic_type: Option<&str>,
    memo: &mut std::collections::HashMap<usize, String>,
) -> Option<SemanticNode> {
    // When inside a class-like node, its direct children see the class as
    // their enclosing context for PULL_UP / PUSH_DOWN detection.
    let own_class_label: Option<String> = if is_class_like(&node.node_type) {
        Some(label_for(node))
    } else {
        None
    };
    let child_parent_class: Option<&str> = own_class_label.as_deref().or(parent_class);
    // Recoverable syntax errors must survive semantic pruning so the core can
    // choose a source-preserving review instead of declaring empty trees equal.
    let semantic_here = node.node_type == "ERROR" || is_semantic(&node.node_type);
    let child_semantic_type = if semantic_here {
        Some(node.node_type.as_str())
    } else {
        parent_semantic_type
    };

    let children: Vec<SemanticNode> = node
        .children
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            convert(
                c,
                &format!("{}.{}", id_prefix, i),
                child_parent_class,
                child_semantic_type,
                memo,
            )
        })
        .collect();
    let signature_leaf =
        node.is_leaf() && is_signature_name_leaf(&node.node_type) && parent_semantic_type
            .map(is_review_name_context)
            .unwrap_or(false);
    let literal_evidence_leaf = node.is_leaf()
        && is_literal_evidence_leaf(&node.node_type)
        && parent_semantic_type
            .map(|node_type| !is_signature_context(node_type))
            .unwrap_or(false);
    if !semantic_here && !signature_leaf && !literal_evidence_leaf && children.is_empty() {
        return None;
    }

    let hash = structural_hash_with_memo(node, memo);

    let mut builder = SemanticNodeBuilder::new(
        id_prefix,
        &node.node_type,
        label_for(node),
        node.start_line,
        node.start_col,
        node.end_line,
        node.end_col,
        hash,
    )
    .children(children);

    // Tag method-like nodes with the enclosing class for PULL_UP / PUSH_DOWN.
    if is_method_like(&node.node_type) {
        if let Some(class_name) = parent_class {
            builder = builder.parent_type(class_name);
        }
    }

    // Privacy-safe facts: async-ness is the one fact this parser can positively determine
    // from the node type alone (a flag, never text/names/literals). The engine derives
    // param_count/returns/body for every Wasm-parsed language from the pruned tree.
    if is_async_node_type(&node.node_type) {
        builder = builder.facts(NodeFacts {
            is_async: Some(true),
            ..NodeFacts::default()
        });
    }

    Some(builder.build())
}

/// The distinct node type for an `async` function/method, or `None` when the node is not a
/// function form or carries no `async` keyword.
///
/// tree-sitter-javascript / -typescript encode `async` as an ANONYMOUS keyword token:
/// `async function f() {}` is a plain `function_declaration` whose `async` child is unnamed.
/// `node_to_cst` walks named children only, so the token was dropped and `function f()` vs
/// `async function f()` serialised byte-identically — the toggle read as STYLE-ONLY even
/// though every call site now receives a Promise (the #30 class). Mirror the python parser's
/// `async_function_def` treatment and mint a distinct type so async-ness survives.
///
/// Unlike python's `async def`, the `async` token is not always first (`static async m()`),
/// so scan the direct children instead of testing `child(0)`. `async` used as a plain name
/// (`function async() {}`) parses as an `identifier`, never as an `async` keyword node, so
/// this cannot false-positive.
fn async_variant_of(node: tree_sitter::Node<'_>) -> Option<&'static str> {
    let variant = match node.kind() {
        "function_declaration" => "async_function_declaration",
        "function" => "async_function",
        "function_expression" => "async_function_expression",
        "arrow_function" => "async_arrow_function",
        "generator_function_declaration" => "async_generator_function_declaration",
        "generator_function" => "async_generator_function",
        "method_definition" => "async_method_definition",
        _ => return None,
    };
    let mut cursor = node.walk();
    let has_async = node.children(&mut cursor).any(|c| c.kind() == "async");
    has_async.then_some(variant)
}

/// Node type of the hidden child that puts a node's unnamed tokens into its hash.
const UNNAMED_TOKENS: &str = "unnamed_tokens";

/// Punctuation, quotes, and the words that every node of their type has: another spelling, or
/// already clear from the node's type. `async` is in the node type too.
const IMPLIED_TOKENS: &[&str] = &[
    "(", ")", "{", "}", "[", "]", "<", ">", "/>", "</", ",", ";", ":", ".", "\"", "'", "`", "=>",
    "async", "function", "return", "export", "import", "from", "class", "interface", "if",
];

/// The words and marks of `node` that the grammar leaves unnamed, such as `static`, `readonly`,
/// `get`, `type` and `?`. Only named children reach the tree, so without these `static a` and `a`
/// gave one hash and the edit was called style only (core issue #401).
///
/// The core recovers operators and the words of a `for` header itself, so those are left out.
fn unnamed_tokens(node: tree_sitter::Node<'_>, words: &[&str]) -> Option<CstNode> {
    const RECOVERED_BY_CORE: &[&str] = &["binary", "unary", "update_expression", "assignment"];
    let kind = node.kind();
    if kind == "for_in_statement" || RECOVERED_BY_CORE.iter().any(|part| kind.contains(part)) {
        return None;
    }
    Some(CstNode {
        node_type: UNNAMED_TOKENS.to_string(),
        named: false,
        text: Some(words.join(" ")),
        start_line: node.start_position().row as u32,
        start_col: node.start_position().column as u32,
        end_line: node.end_position().row as u32,
        end_col: node.end_position().column as u32,
        children: Vec::new(),
    })
}

/// The text that a multi-line JSX text renders, and the bytes of the node that hold it.
///
/// JSX drops the white space around a line break and the lines that have nothing else, and joins
/// the lines that are left with one space. So the indentation and the line breaks of
/// `<p>\n  hi\n</p>` are layout. White space on one line is content, and is kept.
fn rendered_jsx_text(node: tree_sitter::Node<'_>, text: &str) -> (String, std::ops::Range<usize>) {
    let space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r');
    // The grammar ends the text at a character reference, but JSX does not, so a line break
    // beside `&amp;` is a space.
    let continues = |sibling: Option<tree_sitter::Node<'_>>| {
        sibling.is_some_and(|sibling| sibling.kind() == "html_character_reference")
    };
    let (before, after) = (continues(node.prev_sibling()), continues(node.next_sibling()));
    let lines: Vec<&str> = text.split(['\n', '\r']).collect();
    let mut parts: Vec<&str> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let (first, last) = (index == 0, index + 1 == lines.len());
        let mut line = *line;
        if !first {
            line = line.trim_start_matches(space);
        }
        if !last {
            line = line.trim_end_matches(space);
        }
        if !line.is_empty() || (first && before) || (last && after) {
            parts.push(line);
        }
    }
    let start = if parts.first().is_some_and(|part| text.starts_with(part) && !part.is_empty()) {
        0
    } else {
        text.len() - text.trim_start_matches(space).len()
    };
    let end = if parts.last().is_some_and(|part| text.ends_with(part) && !part.is_empty()) {
        text.len()
    } else {
        text.trim_end_matches(space).len()
    };
    (parts.join(" "), if start < end { start..end } else { 0..text.len() })
}

/// Whether white space outside ASCII, such as a no-break space, is beside a line break. TypeScript
/// drops it and Babel keeps it, so what the text renders is not known.
fn has_disputed_space(text: &str) -> bool {
    let layout = |c: char| matches!(c, ' ' | '\t');
    let disputed = |c: char| c.is_whitespace() && !c.is_ascii();
    let lines: Vec<&str> = text.split(['\n', '\r']).collect();
    lines.iter().enumerate().any(|(index, line)| {
        (index > 0 && line.trim_start_matches(layout).starts_with(disputed))
            || (index + 1 < lines.len() && line.trim_end_matches(layout).ends_with(disputed))
    })
}

/// The row and column `offset` bytes into a node's text.
fn point_in(node: tree_sitter::Node<'_>, text: &str, offset: usize) -> (u32, u32) {
    let before = &text[..offset];
    let start = node.start_position();
    let row = start.row + before.matches('\n').count();
    let col = before.rfind('\n').map_or(start.column + offset, |line| offset - line - 1);
    (row as u32, col as u32)
}

fn node_to_cst(node: tree_sitter::Node<'_>, source: &[u8]) -> CstNode {
    if node.kind() == "jsx_text" && !node.is_missing() {
        let text = node.utf8_text(source).unwrap_or("");
        if text.contains(['\n', '\r']) && !has_disputed_space(text) {
            let (rendered, bytes) = rendered_jsx_text(node, text);
            let (start_line, start_col) = point_in(node, text, bytes.start);
            let (end_line, end_col) = point_in(node, text, bytes.end);
            return CstNode {
                node_type: "jsx_text".to_string(),
                named: true,
                text: Some(rendered),
                start_line,
                start_col,
                end_line,
                end_col,
                children: Vec::new(),
            };
        }
    }
    let mut children: Vec<CstNode> = Vec::new();
    let mut words: Vec<&str> = Vec::new();
    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            let child = cursor.node();
            if child.is_named() || child.is_error() || child.is_missing() {
                children.push(node_to_cst(child, source));
            } else if !IMPLIED_TOKENS.contains(&child.kind()) {
                words.push(child.kind());
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    // Last, so that every other child keeps its position and its id. A leaf's text has the tokens.
    if !children.is_empty() && !words.is_empty() {
        children.extend(unnamed_tokens(node, &words));
    }

    let text = if children.is_empty() {
        // This text feeds structural hashes; clipping a display-sized prefix
        // makes meaningful suffix edits produce identical semantic trees.
        Some(node.utf8_text(source).unwrap_or("").to_string())
    } else {
        None
    };

    CstNode {
        // The existing SemanticNode contract has no missing-token flag. Use
        // the shared ERROR marker while retaining its exact zero-width span.
        node_type: if node.is_missing() {
            "ERROR".to_string()
        } else {
            async_variant_of(node).map(str::to_string)
                .unwrap_or_else(|| node.kind().to_string())
        },
        named: node.is_named(),
        text,
        start_line: node.start_position().row as u32,
        start_col: node.start_position().column as u32,
        end_line: node.end_position().row as u32,
        end_col: node.end_position().column as u32,
        children,
    }
}

fn select_language(language: &str, filename: &str) -> String {
    match language {
        "javascript" | "typescript" | "tsx" => language.to_string(),
        _ => JsTsParser::detect_language(filename.to_string(), String::new()),
    }
}

/// Deepest tree-sitter tree the recursive CST conversion will walk. Some inputs nest one
/// level per character or line (`[[[[`, `((((`), and a few thousand levels overflow the
/// stack, which in the Wasm sandbox is a trap rather than an error. In the sandbox the stack
/// holds about 800 levels, so this leaves half of it free.
const MAX_TREE_DEPTH: usize = 400;

/// Deepest JSON nesting of the output: two levels for each node of the deepest tree. The engine
/// reads far deeper ones and cuts them itself (core #428). Before that it read 128 levels, and a
/// file with a chain of forty calls was refused either way.
const MAX_OUTPUT_JSON_DEPTH: usize = 2 * MAX_TREE_DEPTH + 2;

/// The same limit for a file with syntax errors, where deep nesting is mostly the grammar's
/// recovery and not something the author wrote. It is the depth every JSON reader takes, and
/// the depth the SDK's hostile-input check reads.
const MAX_BROKEN_JSON_DEPTH: usize = 128;

fn error_envelope(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

/// Depth of the tree-sitter tree, measured without recursion.
fn tree_depth(root: tree_sitter::Node<'_>) -> usize {
    let mut cursor = root.walk();
    let (mut depth, mut max) = (1usize, 1usize);
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            max = max.max(depth);
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return max;
            }
            depth -= 1;
        }
    }
}

/// Nesting depth of serialised JSON (strings skipped).
fn json_depth(text: &str) -> usize {
    let (mut depth, mut max, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'[' | b'{' => {
                    depth += 1;
                    max = max.max(depth);
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    max
}

fn bounded_output(json: String, has_errors: bool) -> String {
    let limit = if has_errors { MAX_BROKEN_JSON_DEPTH } else { MAX_OUTPUT_JSON_DEPTH };
    let depth = json_depth(&json);
    if depth > limit {
        return error_envelope(&format!(
            "JavaScript/TypeScript semantic tree nests {depth} JSON levels deep (limit {limit})"
        ));
    }
    json
}

/// The syntax tree, and whether the grammar found errors in the file.
fn parse_source(source: &str, language: &str, filename: &str) -> Result<(CstNode, bool), String> {
    let mut parser = tree_sitter::Parser::new();
    let selected = select_language(language, filename);
    let lang = match selected.as_str() {
        "typescript" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        _ => tree_sitter_javascript::LANGUAGE.into(),
    };
    parser
        .set_language(&lang)
        .map_err(|_| format!("Failed to load {} grammar", selected))?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| "Parse failed".to_string())?;
    let depth = tree_depth(tree.root_node());
    if depth > MAX_TREE_DEPTH {
        return Err(format!("JavaScript/TypeScript syntax tree nests {depth} levels deep (limit {MAX_TREE_DEPTH})"));
    }
    Ok((node_to_cst(tree.root_node(), source.as_bytes()), tree.root_node().has_error()))
}

fn process_impl(source: &str, language: &str, filename: &str) -> String {
    let (root, has_errors) = match parse_source(source, language, filename) {
        Ok(n) => n,
        Err(e) => return error_envelope(&e),
    };
    let mut memo: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    let sem = match convert(&root, "0", None, None, &mut memo) {
        Some(n) => n,
        None => return r#"{"error":"Empty semantic tree"}"#.to_string(),
    };
    match serde_json::to_string(&sem) {
        Ok(s) => bounded_output(s, has_errors),
        Err(e) => error_envelope(&format!("Serialisation error: {e}")),
    }
}

impl Guest for JsTsParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }

    fn grammar_id() -> String {
        "javascript".to_string()
    }

    fn detect_language(filename: String, _content: String) -> String {
        let lower = filename.to_lowercase();
        if lower.ends_with(".tsx") {
            "tsx".to_string()
        } else if lower.ends_with(".ts") || lower.ends_with(".mts") || lower.ends_with(".cts") {
            "typescript".to_string()
        } else if lower.ends_with(".js")
            || lower.ends_with(".mjs")
            || lower.ends_with(".cjs")
            || lower.ends_with(".jsx")
        {
            "javascript".to_string()
        } else {
            String::new()
        }
    }

    fn preprocess_source(source: String) -> String {
        source
    }

    fn process(input: String, language: String, filename: String) -> String {
        process_impl(&input, &language, &filename)
    }

    fn trivia_node_types() -> Vec<String> {
        TRIVIA.iter().map(|s| s.to_string()).collect()
    }

    fn language_ids() -> Vec<String> {
        vec![
            "javascript".to_string(),
            "typescript".to_string(),
            "tsx".to_string(),
        ]
    }

    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }
    fn priority() -> i32 {
        0
    }

    fn example(language: String) -> ExamplePair {
        if language == "typescript" || language == "tsx" {
            return ExamplePair {
                old: "function getUser(id) {\n  return { id: id, name: \"Alice\" };\n}\n\nfunction formatName(user) {\n  return user.name.toUpperCase();\n}\n".to_string(),
                new: "interface User {\n  id: number;\n  name: string;\n}\n\nfunction getUser(id: number): User {\n  return { id, name: \"Alice\" };\n}\n\nfunction formatName(user: User): string {\n  return user.name.toUpperCase();\n}\n".to_string(),
            };
        }
        ExamplePair {
            old: "var PI = 3.14159;\n\nfunction circleArea(radius) {\n  return PI * radius * radius;\n}\n\nfunction greet(name) {\n  return \"Hello, \" + name + \"!\";\n}\n\nmodule.exports = { circleArea, greet };\n".to_string(),
            new: "const PI = 3.14159;\n\nconst circleArea = (radius) => PI * radius ** 2;\n\nconst greet = (name) => `Hello, ${name}!`;\n\nmodule.exports = { circleArea, greet };\n".to_string(),
        }
    }
}

export!(JsTsParser);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        JsTsParser::process(source.to_string(), "javascript".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        JsTsParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            ("example.tsx", "", "tsx"),
            ("example.ts", "", "typescript"),
            ("example.mts", "", "typescript"),
            ("example.cts", "", "typescript"),
            ("example.js", "", "javascript"),
            ("example.mjs", "", "javascript"),
            ("example.cjs", "", "javascript"),
            ("example.jsx", "", "javascript"),
            ("notes.unrecognised-extension", "", ""),
        ],
        grammar_id: "javascript",
        language_ids: ["javascript", "typescript", "tsx"],
        samples: [
            &JsTsParser::example("javascript".to_string()).old,
            &JsTsParser::example("javascript".to_string()).new,
        ],
        exported_grammar_id: JsTsParser::grammar_id,
        exported_language_ids: JsTsParser::language_ids,
    }
    use crate::exports::intentdiff::plugin::parser::Guest;
    use intentumdiff_plugin_sdk::testing as t;

    fn find_literal<'a>(node: &'a serde_json::Value, kind: &str) -> Option<&'a serde_json::Value> {
        if node["node_type"] == kind {
            return Some(node);
        }
        node["children"]
            .as_array()?
            .iter()
            .find_map(|child| find_literal(child, kind))
    }

    #[test]
    fn long_literal_suffix_edits_change_semantic_hash() {
        for (language, filename) in [
            ("javascript", "a.js"),
            ("typescript", "a.ts"),
            ("tsx", "a.tsx"),
        ] {
            for delimiter in ['"', '`'] {
                for length in [4095, 4096, 4097, 4200, 16384] {
                    let prefix = "a".repeat(length);
                    let old = format!("const value = {delimiter}{prefix}x{delimiter};\n");
                    let new = format!("const value = {delimiter}{prefix}y{delimiter};\n");
                    let old_tree: serde_json::Value =
                        serde_json::from_str(&process_impl(&old, language, filename)).unwrap();
                    let new_tree: serde_json::Value =
                        serde_json::from_str(&process_impl(&new, language, filename)).unwrap();
                    assert!(
                        !has_error(&old_tree) && !has_error(&new_tree),
                        "{filename}: valid long literal"
                    );
                    assert_ne!(old_tree["structural_hash"], new_tree["structural_hash"],
                        "{filename}: suffix edit after {length} characters in {delimiter} literal must survive hashing");
                }
            }
        }
    }

    #[test]
    fn long_unicode_literal_keeps_full_leaf_text_and_byte_span() {
        let payload = format!("{}x", "é🦀".repeat(2100));
        for (language, filename) in [
            ("javascript", "a.js"),
            ("typescript", "a.ts"),
            ("tsx", "a.tsx"),
        ] {
            for delimiter in ['"', '`'] {
                let source = format!("const value = {delimiter}{payload}{delimiter};\n");
                let cst = parse_source(&source, language, filename).unwrap().0;
                let leaf = cst
                    .walk()
                    .find(|node| node.text.as_deref() == Some(payload.as_str()))
                    .unwrap_or_else(|| {
                        panic!("{filename}: complete Unicode literal text must reach the CST")
                    });
                assert_eq!(leaf.start_line, 0);
                assert_eq!(leaf.end_line, 0);
                assert_eq!(
                    &source[leaf.start_col as usize..leaf.end_col as usize],
                    payload
                );
                assert_eq!(leaf.end_col - leaf.start_col, payload.len() as u32);
                let changed = source.replace(&payload, &format!("{}y", "é🦀".repeat(2100)));
                let old_tree: serde_json::Value =
                    serde_json::from_str(&process_impl(&source, language, filename)).unwrap();
                let new_tree: serde_json::Value =
                    serde_json::from_str(&process_impl(&changed, language, filename)).unwrap();
                assert_ne!(
                    old_tree["structural_hash"], new_tree["structural_hash"],
                    "{filename}: Unicode suffix edit"
                );
            }
        }
    }

    #[test]
    fn long_unchanged_literals_keep_deterministic_hashes_across_trivia() {
        let payload = "x".repeat(4200);
        for (language, filename) in [
            ("javascript", "a.js"),
            ("typescript", "a.ts"),
            ("tsx", "a.tsx"),
        ] {
            for (delimiter, kind) in [('"', "string"), ('`', "template_string")] {
                let source = format!("const value = {delimiter}{payload}{delimiter};\n");
                let restyled =
                    format!("// description\nconst value  =  {delimiter}{payload}{delimiter} ;\n");
                let original_output = process_impl(&source, language, filename);
                assert_eq!(
                    original_output,
                    process_impl(&source, language, filename),
                    "{filename}: deterministic parse"
                );
                let original: serde_json::Value = serde_json::from_str(&original_output).unwrap();
                let styled: serde_json::Value =
                    serde_json::from_str(&process_impl(&restyled, language, filename)).unwrap();
                assert!(!has_error(&original) && !has_error(&styled));
                let original_literal =
                    find_literal(&original, kind).expect("original literal node");
                let styled_literal = find_literal(&styled, kind).expect("restyled literal node");
                assert_eq!(
                    original_literal["structural_hash"], styled_literal["structural_hash"],
                    "{filename}: trivia outside an unchanged literal must not change its hash"
                );
            }
        }
    }

    fn has_error(node: &serde_json::Value) -> bool {
        node["node_type"] == "ERROR" || node["children"].as_array()
            .is_some_and(|children| children.iter().any(has_error))
    }

    fn find_jsx_text<'a>(node: &'a serde_json::Value, expected: &str) -> Option<&'a serde_json::Value> {
        if node["node_type"] == "jsx_text" && node["label"] == expected {
            return Some(node);
        }
        node["children"].as_array()?.iter().find_map(|child| find_jsx_text(child, expected))
    }

    #[test]
    fn jsx_text_edit_retains_original_utf8_byte_span_and_distinct_hash() {
        for (language, filename) in [("javascript", "view.jsx"), ("tsx", "view.tsx")] {
            let old = "export function Hello() {\n  return <span>Alïcë</span>;\n}\n";
            let new = old.replace("Alïcë", "AlïcëX");
            let old_tree: serde_json::Value = serde_json::from_str(
                &process_impl(old, language, filename)).expect("old parser JSON");
            let new_tree: serde_json::Value = serde_json::from_str(
                &process_impl(&new, language, filename)).expect("new parser JSON");
            let old_text = find_jsx_text(&old_tree, "Alïcë")
                .unwrap_or_else(|| panic!("{filename}: missing old JSX text leaf: {old_tree}"));
            let new_text = find_jsx_text(&new_tree, "AlïcëX")
                .unwrap_or_else(|| panic!("{filename}: missing new JSX text leaf: {new_tree}"));
            let col = old.lines().nth(1).unwrap().find("Alïcë").unwrap() as u64;
            for (node, label) in [(old_text, "Alïcë"), (new_text, "AlïcëX")] {
                assert_eq!(node["position"]["start_line"].as_u64(), Some(1), "{filename}");
                assert_eq!(node["position"]["end_line"].as_u64(), Some(1), "{filename}");
                assert_eq!(node["position"]["start_col"].as_u64(), Some(col), "{filename}");
                assert_eq!(node["position"]["end_col"].as_u64(),
                    Some(col + label.len() as u64), "{filename}");
            }
            assert_ne!(old_text["structural_hash"], new_text["structural_hash"],
                "{filename}: a rendered text edit must change Rust structural evidence");
        }
    }

    #[test]
    fn jsx_nested_text_retained_separately_from_attributes_and_whitespace() {
        for (language, filename) in [("javascript", "view.jsx"), ("tsx", "view.tsx")] {
            let source = "const view = <section>\n  <h1>Hello World</h1>\n  <p title=\"greeting\">Alice</p>\n</section>;\n";
            let tree: serde_json::Value = serde_json::from_str(
                &process_impl(source, language, filename)).expect("parser JSON");
            for label in ["Hello World", "Alice"] {
                let node = find_jsx_text(&tree, label)
                    .unwrap_or_else(|| panic!("{filename}: missing nested JSX text {label:?}: {tree}"));
                let pos = &node["position"];
                assert!(pos["end_col"].as_u64().unwrap() > pos["start_col"].as_u64().unwrap());
            }
        }
    }

    /// The labels of the JSX text of an element, and where the first one is.
    fn jsx_texts(element: &str) -> (Vec<String>, serde_json::Value) {
        fn collect(node: &serde_json::Value, found: &mut Vec<serde_json::Value>) {
            if node["node_type"] == "jsx_text" {
                found.push(node.clone());
            }
            node["children"].as_array().into_iter().flatten().for_each(|c| collect(c, found));
        }
        let mut found = Vec::new();
        collect(&tree(&format!("x = {element};\n"), "tsx", "a.tsx"), &mut found);
        let labels = found.iter().map(|n| n["label"].as_str().unwrap().to_string()).collect();
        (labels, found.first().map_or(serde_json::Value::Null, |n| n["position"].clone()))
    }

    #[test]
    fn jsx_text_is_what_the_element_renders() {
        for (element, expected) in [
            ("<p>hi</p>", vec!["hi"]),
            ("<p>\n  hi\n</p>", vec!["hi"]),
            ("<p>\r\n\thi\r\n</p>", vec!["hi"]),
            ("<p>\n  hi\n\n      there\n</p>", vec!["hi there"]),
            // White space on one line is content.
            ("<p>a  b</p>", vec!["a  b"]),
            ("<p> hi</p>", vec![" hi"]),
            ("<p>\n  hi <b>x</b> y\n</p>", vec!["hi ", "x", " y"]),
            ("<p>\n  hi\n  <b>x</b>\n</p>", vec!["hi", "x"]),
            // A line break beside a character reference is a space.
            ("<p>\n  a &amp;\n  b\n</p>", vec!["a ", " b"]),
            ("<p>\n  a\n  &amp; b\n</p>", vec!["a ", " b"]),
            // Compilers disagree about a no-break space beside a line break, so the source is kept.
            ("<p>\n  \u{a0}hi\n</p>", vec!["\n  \u{a0}hi\n"]),
            ("<p>\n  h\u{a0}i\n</p>", vec!["h\u{a0}i"]),
        ] {
            assert_eq!(jsx_texts(element).0, expected, "{element:?}");
        }
        let position = jsx_texts("<p>\n  h\u{ef}\n  there\n</p>").1;
        assert_eq!(
            ["start_line", "start_col", "end_line", "end_col"].map(|key| position[key].as_u64().unwrap()),
            [1, 2, 2, 7]
        );
    }

    #[test]
    fn jsx_layout_does_not_change_the_hash() {
        let hash = |element: &str| tree(&format!("x = {element};\n"), "tsx", "a.tsx")["structural_hash"].clone();
        assert_eq!(hash("<p>hi there</p>"), hash("<p>\n    hi\n    there\n</p>"));
        assert_ne!(hash("<p>hi there</p>"), hash("<p>\n    hi\n    you\n</p>"));
        assert_ne!(hash("<p>a\n\u{a0}b</p>"), hash("<p>a \u{a0}b</p>"));
        assert_ne!(hash("<p>\n  hi <b>x</b>\n</p>"), hash("<p>\n  hi\n  <b>x</b>\n</p>"));
    }

    fn find_node<'a>(
        node: &'a serde_json::Value,
        kind: &str,
        label: &str,
    ) -> Option<&'a serde_json::Value> {
        if node["node_type"] == kind && node["label"] == label {
            return Some(node);
        }
        node["children"]
            .as_array()?
            .iter()
            .find_map(|child| find_node(child, kind, label))
    }

    fn tree(source: &str, language: &str, filename: &str) -> serde_json::Value {
        serde_json::from_str(&process_impl(source, language, filename)).expect("parser JSON")
    }

    #[test]
    fn jsx_boolean_prop_value_edit_retains_value_leaf_under_named_prop() {
        // Exact web-tsx-disabled_prop pair from #9.
        let old = "export const Action = () => <button disabled={true}>Go</button>;\n";
        let new = "export const Action = () => <button disabled={false}>Go</button>;\n";
        for (language, filename) in [("javascript", "a.jsx"), ("tsx", "a.tsx")] {
            let old_tree = tree(old, language, filename);
            let new_tree = tree(new, language, filename);
            let old_prop = find_node(&old_tree, "jsx_attribute", "disabled")
                .unwrap_or_else(|| panic!("{filename}: prop named by attribute: {old_tree}"));
            let new_prop = find_node(&new_tree, "jsx_attribute", "disabled")
                .unwrap_or_else(|| panic!("{filename}: prop named by attribute: {new_tree}"));
            let old_value = find_node(old_prop, "true", "true")
                .unwrap_or_else(|| panic!("{filename}: old value leaf: {old_prop}"));
            let new_value = find_node(new_prop, "false", "false")
                .unwrap_or_else(|| panic!("{filename}: new value leaf: {new_prop}"));
            let col = old.find("true").unwrap() as u64;
            for (node, len) in [(old_value, 4u64), (new_value, 5u64)] {
                assert_eq!(node["position"]["start_line"].as_u64(), Some(0));
                assert_eq!(node["position"]["end_line"].as_u64(), Some(0));
                assert_eq!(node["position"]["start_col"].as_u64(), Some(col), "{filename}");
                assert_eq!(node["position"]["end_col"].as_u64(), Some(col + len), "{filename}");
            }
            assert_ne!(old_value["structural_hash"], new_value["structural_hash"]);
            assert_ne!(old_prop["structural_hash"], new_prop["structural_hash"]);
            assert_ne!(old_tree["structural_hash"], new_tree["structural_hash"]);
        }
    }

    #[test]
    fn jsx_boolean_prop_identity_and_spacing_keep_hashes() {
        let old = "export const Action = () => <button disabled={true}>Go</button>;\n";
        let spaced = "export const Action = () =>  <button disabled={ true }>Go</button>;\n";
        for (language, filename) in [("javascript", "a.jsx"), ("tsx", "a.tsx")] {
            let output = process_impl(old, language, filename);
            assert_eq!(output, process_impl(old, language, filename), "{filename}: deterministic");
            let original: serde_json::Value = serde_json::from_str(&output).unwrap();
            let restyled = tree(spaced, language, filename);
            assert_eq!(
                original["structural_hash"], restyled["structural_hash"],
                "{filename}: whitespace inside an expression container is not a prop change"
            );
        }
    }

    #[test]
    fn keyword_literal_values_are_retained_as_evidence() {
        for (language, filename) in [
            ("javascript", "a.js"),
            ("typescript", "a.ts"),
            ("tsx", "a.tsx"),
        ] {
            for (value, kind) in [
                ("true", "true"),
                ("false", "false"),
                ("null", "null"),
                ("undefined", "undefined"),
            ] {
                let source = format!("export function f() {{ return {value}; }}\n");
                let parsed = tree(&source, language, filename);
                find_node(&parsed, kind, value)
                    .unwrap_or_else(|| panic!("{filename}: missing {value} leaf: {parsed}"));
            }
            let source = "const v = <Panel value={null} hidden={undefined} />;\n";
            if language != "typescript" {
                let parsed = tree(source, language, filename);
                let value = find_node(&parsed, "jsx_attribute", "value").expect("value prop");
                find_node(value, "null", "null").expect("null leaf under value prop");
                let hidden = find_node(&parsed, "jsx_attribute", "hidden").expect("hidden prop");
                find_node(hidden, "undefined", "undefined").expect("undefined leaf");
            }
        }
    }

    #[test]
    fn jsx_namespaced_and_bare_attribute_names_label_the_prop() {
        let parsed = tree("const v = <svg xlink:href=\"#a\"><input checked /></svg>;\n", "tsx", "a.tsx");
        find_node(&parsed, "jsx_attribute", "xlink:href").unwrap_or_else(|| panic!("{parsed}"));
        find_node(&parsed, "jsx_attribute", "checked").unwrap_or_else(|| panic!("{parsed}"));
    }

    #[test]
    fn incomplete_syntax_preserves_error_evidence() {
        for (language, filename, sources) in [
            ("javascript", "a.js", vec!["function f(", "function g(", "function f() {", "const x = \"unfinished", "let x = (1 + 2;"]),
            ("typescript", "a.ts", vec!["function f(", "function g(", "const x: = 1", "interface A { x:"]),
            ("tsx", "a.tsx", vec!["function f(", "const x = <Panel>"]),
        ] {
            for source in sources {
                let output = process_impl(source, language, filename);
                let tree: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert!(has_error(&tree), "{filename}: {source:?}: {output}");
                assert_eq!(output, process_impl(source, language, filename));
            }
        }
    }

    #[test]
    fn missing_token_keeps_zero_width_position_and_unique_ids() {
        let tree: serde_json::Value = serde_json::from_str(
            &process_impl("let x = (1 + 2;", "javascript", "a.js")).unwrap();
        let mut stack = vec![&tree];
        let mut ids = std::collections::HashSet::new();
        let mut missing = false;
        while let Some(node) = stack.pop() {
            assert!(ids.insert(node["id"].as_str().unwrap()));
            if node["node_type"] == "ERROR" && node["position"]["start_col"] == 14 {
                assert_eq!(node["position"], serde_json::json!({
                    "start_line":0,"end_line":0,"start_col":14,"end_col":14}));
                missing = true;
            }
            if let Some(children) = node["children"].as_array() { stack.extend(children); }
        }
        assert!(missing, "missing closing parenthesis must retain its insertion point: {tree}");
    }

    #[test]
    fn valid_recovery_and_trivia_do_not_invent_errors() {
        for source in ["", "// comment only\n", "function f() {}", "const x = (1 + 2);", "function g(a: number): number { return a; }"] {
            let tree: serde_json::Value = serde_json::from_str(&process_impl(source, "typescript", "a.ts")).unwrap();
            assert!(!has_error(&tree), "{source}: {tree}");
        }
    }

    #[test]
    fn grammar_id_nonempty() {
        assert!(!JsTsParser::grammar_id().is_empty());
    }

    #[test]
    fn language_ids_contain_grammar_id() {
        let gid = JsTsParser::grammar_id();
        let ids = JsTsParser::language_ids();
        assert!(
            ids.contains(&gid),
            "language_ids {:?} must contain {:?}",
            ids,
            gid
        );
    }

    #[test]
    fn detect_language_known_ext() {
        let r = JsTsParser::detect_language("test.js".to_string(), "".to_string());
        assert_eq!(r.as_str(), "javascript");
    }

    #[test]
    fn detect_language_unknown_ext() {
        let r =
            JsTsParser::detect_language("test.xyz_notareal_ext_9z8y".to_string(), "".to_string());
        assert_eq!(r.as_str(), "");
    }

    #[test]
    fn process_impl_empty_returns_valid_json() {
        let out = process_impl("", "javascript", "test.js");
        t::assert_valid_json(&out, "process(empty)");
    }

    #[test]
    fn process_impl_whitespace_returns_valid_json() {
        let out = process_impl("   \n  ", "javascript", "test.js");
        t::assert_valid_json(&out, "process(whitespace)");
    }

    // ---- issue #30: async-ness must survive into the tree, never style-only ----

    /// The whole defect in one assertion: the two sides must not serialise identically.
    fn assert_async_toggle_visible(plain: &str, asyncy: &str, language: &str, filename: &str) {
        let old = process_impl(plain, language, filename);
        let new = process_impl(asyncy, language, filename);
        assert_ne!(
            old, new,
            "async toggle produced byte-identical trees for {filename}: {plain:?} vs {asyncy:?}"
        );
    }

    #[test]
    fn async_toggle_changes_the_tree() {
        for (plain, asyncy) in [
            ("function f() { return 1; }", "async function f() { return 1; }"),
            ("const f = () => 1;", "const f = async () => 1;"),
            ("const f = function () { return 1; };", "const f = async function () { return 1; };"),
            ("class C { m() { return 1; } }", "class C { async m() { return 1; } }"),
            ("class C { static m() { return 1; } }", "class C { static async m() { return 1; } }"),
            ("function* g() { yield 1; }", "async function* g() { yield 1; }"),
        ] {
            assert_async_toggle_visible(plain, asyncy, "javascript", "test.js");
            assert_async_toggle_visible(plain, asyncy, "typescript", "test.ts");
        }
    }

    #[test]
    fn async_function_declaration_is_emitted_with_is_async_fact() {
        let out = process_impl("async function f() { return 1; }", "javascript", "test.js");
        assert!(
            out.contains("async_function_declaration"),
            "expected an async_function_declaration node, got: {out}"
        );
        assert!(
            out.contains("\"is_async\":true"),
            "expected the is_async NodeFacts flag, got: {out}"
        );
    }

    #[test]
    fn async_method_definition_is_emitted() {
        let out = process_impl("class C { async m() {} }", "javascript", "test.js");
        assert!(
            out.contains("async_method_definition"),
            "expected an async_method_definition node, got: {out}"
        );
    }

    /// `async` used as an ordinary name is an `identifier`, never the keyword token, so the
    /// scan in `async_variant_of` must not mint an async variant for it.
    #[test]
    fn async_as_a_plain_name_is_not_an_async_function() {
        let out = process_impl("function async() { return 1; }", "javascript", "test.js");
        assert!(
            !out.contains("async_function_declaration"),
            "`function async()` is not an async function, got: {out}"
        );
    }

    /// A plain function must keep its original node type and emit no facts.
    #[test]
    fn plain_function_is_untouched() {
        let out = process_impl("function f() { return 1; }", "javascript", "test.js");
        assert!(out.contains("function_declaration"), "got: {out}");
        assert!(!out.contains("async_"), "plain function gained async vocabulary: {out}");
        assert!(!out.contains("is_async"), "plain function gained an is_async fact: {out}");
    }
}

#[cfg(test)]
mod depth_limit_tests {
    use super::*;

    fn error_of(out: &str) -> Option<String> {
        // A tree can nest deeper than serde_json reads by default; an envelope never does.
        if !out.starts_with("{\"error\"") {
            return None;
        }
        let v: serde_json::Value = serde_json::from_str(out).expect("valid JSON");
        v.get("error").and_then(|e| e.as_str()).map(str::to_string)
    }

    #[test]
    fn deeply_nested_input_is_an_error_not_a_stack_overflow() {
        for input in ["[".repeat(5_000), "(".repeat(5_000), "{".repeat(5_000), "- ".repeat(5_000), "x\n".repeat(5_000)] {
            let out = process_impl(&input, "typescript", "");
            serde_json::from_str::<serde_json::Value>(&out).expect("valid JSON");
        }
        for (open, close) in [("[", "]"), ("(", ")"), ("{", "}")] {
            let balanced = format!("{}{}", open.repeat(5_000), close.repeat(5_000));
            let out = process_impl(&balanced, "typescript", "");
            assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "{open}: depth {}", json_depth(&out));
            if let Some(message) = error_of(&out) {
                assert!(!message.is_empty());
            }
        }
    }

    #[test]
    fn long_chains_and_sums_are_read() {
        for (shape, expression) in [
            ("sum", vec!["1"; 151].join(" + ")),
            ("chain", format!("q{}", ".f(1)".repeat(60))),
            ("calls", format!("{}1{}", "f(".repeat(60), ")".repeat(60))),
        ] {
            let source = format!("const x = {};\n", expression);
            let out = process_impl(&source, "typescript", "a.ts");
            assert_eq!(error_of(&out), None, "{shape}");
            assert!(json_depth(&out) > 128, "{shape}: depth {}", json_depth(&out));
        }
    }

    #[test]
    fn a_broken_file_keeps_the_depth_every_reader_takes() {
        let input = format!("{}{}", "(".repeat(256), ")".repeat(256));
        let out = process_impl(&input, "typescript", "a.ts");
        assert!(json_depth(&out) <= MAX_BROKEN_JSON_DEPTH, "depth {}", json_depth(&out));
    }

    #[test]
    fn a_tree_past_the_limit_is_an_error() {
        let source = format!("const x = {};\n", vec!["1"; 2 * MAX_TREE_DEPTH].join(" + "));
        let out = process_impl(&source, "typescript", "a.ts");
        assert!(error_of(&out).is_some_and(|message| !message.is_empty()));
    }

    #[test]
    fn output_the_host_cannot_read_is_an_error_envelope() {
        let input = format!("{}{}", "[{".repeat(128), "}]".repeat(128));
        let out = process_impl(&input, "typescript", "");
        assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "depth {}", json_depth(&out));
    }

    #[test]
    fn json_depth_skips_strings() {
        assert_eq!(json_depth(r#"{"a":["[[[{"]}"#), 2);
        assert_eq!(json_depth(r#"{"a":"\"[["}"#), 1);
    }
}

#[cfg(test)]
mod unnamed_token_tests {
    use super::*;
    use crate::exports::intentdiff::plugin::parser::Guest;

    fn hash_of(source: &str) -> String {
        let tree: serde_json::Value = serde_json::from_str(&JsTsParser::process(
            source.into(), "typescript".into(), "a.ts".into(),
        )).unwrap();
        assert!(tree.get("error").is_none(), "{source}: {tree}");
        tree["structural_hash"].as_str().unwrap().to_owned()
    }

    /// Core issue #401: these pairs gave one hash, so the edit was called style only.
    #[test]
    fn words_and_marks_the_grammar_leaves_unnamed_change_the_hash() {
        for (old, new) in [
            ("interface E { readonly key: string }", "interface E { key: string }"),
            ("interface E { key?: string }", "interface E { key: string }"),
            ("class E { key!: string }", "class E { key: string }"),
            ("class E { static key: string }", "class E { key: string }"),
            ("class E { declare key: string }", "class E { key: string }"),
            ("class E { constructor(readonly a: string) {} }", "class E { constructor(a: string) {} }"),
            ("class E { get a() { return 1 } }", "class E { a() { return 1 } }"),
            ("class E { get a() { return 1 } }", "class E { set a() { return 1 } }"),
            ("class E { async *f() {} }", "class E { async f() {} }"),
            ("type T = { readonly [K in A]: B }", "type T = { [K in A]: B }"),
            ("import type { A } from 'a'", "import { A } from 'a'"),
            ("export default a", "export = a"),
            ("let a = 1", "const a = 1"),
            ("const enum A { a }", "enum A { a }"),
            ("f?.(a)", "f(a)"),
            ("function* f() { yield* a }", "function* f() { yield a }"),
        ] {
            assert_ne!(hash_of(old), hash_of(new), "{old} | {new}");
        }
    }

    /// The label is a list of the names, and a comment between them is not one.
    #[test]
    fn a_comment_is_not_a_parameter() {
        fn labels(node: &serde_json::Value, out: &mut Vec<String>) {
            if node["node_type"] == "formal_parameters" {
                out.push(node["label"].as_str().unwrap().to_owned());
            }
            node["children"].as_array().into_iter().flatten().for_each(|child| labels(child, out));
        }
        let label = |source: &str| {
            let tree = JsTsParser::process(source.into(), "typescript".into(), "a.ts".into());
            let mut out = Vec::new();
            labels(&serde_json::from_str(&tree).unwrap(), &mut out);
            out
        };
        assert_eq!(label("function f(a = 1, b: string) {}"), ["a, b"]);
        assert_eq!(label("function f(\n  // first\n  a = 1, /* second */ b: string) {}"), ["a, b"]);
    }

    #[test]
    fn layout_and_the_exported_tree_are_as_before() {
        for (old, new) in [
            ("class E { static key: string }", "class E {\n  static   key: string;\n}"),
            ("f(a, b)", "f(a, b,)"),
            ("let a = 'x'", "let  a = 'x';"),
        ] {
            assert_eq!(hash_of(old), hash_of(new), "{old} | {new}");
        }
        let tree = JsTsParser::process("class E { static key: string }".into(), "typescript".into(), "a.ts".into());
        assert!(!tree.contains(UNNAMED_TOKENS), "{tree}");
    }
}
