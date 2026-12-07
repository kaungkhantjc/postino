//! Lightweight Tree-sitter JavaScript symbol extraction and standard built-ins for script
//! autocompletion (`state/script_completion.rs`).
//!
//! Uses a thread-local `tree_sitter::Parser` loaded once with `tree_sitter_javascript::LANGUAGE`,
//! capped at [`MAX_PARSE_BYTES`] so huge pasted scripts never stall typing. Only called on
//! completion triggers or `Ctrl+Space`, never during `render`.

use std::cell::RefCell;
use std::collections::HashSet;

use tree_sitter::{Node, Parser};

/// Largest script size (in bytes) parsed by Tree-sitter for local symbol extraction.
pub const MAX_PARSE_BYTES: usize = 256 * 1024;

thread_local! {
    static JS_PARSER: RefCell<Option<Parser>> = RefCell::new(init_parser());
}

fn init_parser() -> Option<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_javascript::LANGUAGE.into())
        .ok()?;
    Some(parser)
}

/// Kind of a local JavaScript binding discovered in the script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalKind {
    /// `const`, `let`, `var`, `catch`, or `import` binding.
    Variable,
    /// `function` declaration or variable initialized with a function / arrow expression.
    Function,
    /// `class` declaration.
    Class,
    /// Function, arrow, or method parameter.
    Parameter,
}

impl LocalKind {
    /// Short label shown as the completion's detail.
    pub const fn detail(self) -> &'static str {
        match self {
            Self::Variable => "local",
            Self::Function => "function",
            Self::Class => "class",
            Self::Parameter => "param",
        }
    }
}

/// One local JavaScript symbol visible at the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSymbol {
    /// The identifier name.
    pub name: String,
    /// What kind of binding it is.
    pub kind: LocalKind,
}

/// Extracts local JavaScript symbols visible at byte offset `cursor` in `text`, walking from
/// innermost enclosing scope to outermost (inner bindings shadow outer ones).
///
/// Excludes any identifier whose byte range spans `cursor` so the prefix currently being typed is
/// never offered back to itself. Returns an empty list if `text` exceeds [`MAX_PARSE_BYTES`] or
/// fails to parse.
pub fn local_symbols(text: &str, cursor: usize) -> Vec<LocalSymbol> {
    if text.is_empty() || text.len() > MAX_PARSE_BYTES || !text.is_char_boundary(cursor) {
        return Vec::new();
    }
    let tree = JS_PARSER.with(|cell| {
        let mut guard = cell.borrow_mut();
        guard.as_mut().and_then(|parser| parser.parse(text, None))
    });
    let Some(tree) = tree else {
        return Vec::new();
    };
    let root = tree.root_node();
    let probe = cursor.saturating_sub(1).min(text.len().saturating_sub(1));
    let mut current = root.descendant_for_byte_range(probe, probe).or(Some(root));

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let source = text.as_bytes();

    while let Some(node) = current {
        collect_scope_bindings(node, source, cursor, &mut seen, &mut out);
        current = node.parent();
    }
    out
}

/// Collects bindings introduced directly by `scope_node` that are visible at `cursor`.
fn collect_scope_bindings(
    scope_node: Node<'_>,
    source: &[u8],
    cursor: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<LocalSymbol>,
) {
    match scope_node.kind() {
        "program" | "statement_block" => {
            let mut walk = scope_node.walk();
            for child in scope_node.named_children(&mut walk) {
                collect_statement_bindings(child, source, cursor, seen, out);
            }
        }
        "function_declaration"
        | "generator_function_declaration"
        | "function_expression"
        | "generator_function"
        | "arrow_function"
        | "method_definition" => {
            if let Some(params) = scope_node.child_by_field_name("parameters") {
                collect_pattern_idents(params, LocalKind::Parameter, source, cursor, seen, out);
            } else if let Some(param) = scope_node.child_by_field_name("parameter") {
                // Single-parameter arrow function without parentheses: `x => ...`
                collect_pattern_idents(param, LocalKind::Parameter, source, cursor, seen, out);
            }
            if let Some(name) = scope_node.child_by_field_name("name") {
                push_ident(name, LocalKind::Function, source, cursor, seen, out);
            }
        }
        "for_statement" => {
            if let Some(init) = scope_node.child_by_field_name("initializer") {
                collect_statement_bindings(init, source, cursor, seen, out);
            }
        }
        "for_in_statement" => {
            if let Some(left) = scope_node.child_by_field_name("left") {
                collect_pattern_idents(left, LocalKind::Variable, source, cursor, seen, out);
            }
        }
        "catch_clause" => {
            if let Some(param) = scope_node.child_by_field_name("parameter") {
                collect_pattern_idents(param, LocalKind::Variable, source, cursor, seen, out);
            }
        }
        _ => {}
    }
}

/// Collects bindings from a single statement directly inside a `program` or `statement_block`.
fn collect_statement_bindings(
    node: Node<'_>,
    source: &[u8],
    cursor: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<LocalSymbol>,
) {
    match node.kind() {
        "lexical_declaration" | "variable_declaration" => {
            if node.start_byte() >= cursor {
                return;
            }
            let mut walk = node.walk();
            for child in node.named_children(&mut walk) {
                if child.kind() != "variable_declarator" || child.start_byte() >= cursor {
                    continue;
                }
                let kind = child
                    .child_by_field_name("value")
                    .map_or(LocalKind::Variable, |val| {
                        if matches!(
                            val.kind(),
                            "arrow_function" | "function_expression" | "generator_function"
                        ) {
                            LocalKind::Function
                        } else if val.kind() == "class" {
                            LocalKind::Class
                        } else {
                            LocalKind::Variable
                        }
                    });
                if let Some(name) = child.child_by_field_name("name") {
                    collect_pattern_idents(name, kind, source, cursor, seen, out);
                }
            }
        }
        "function_declaration" | "generator_function_declaration" => {
            // Function declarations are hoisted across their block/program.
            if let Some(name) = node.child_by_field_name("name") {
                push_ident(name, LocalKind::Function, source, cursor, seen, out);
            }
        }
        "class_declaration" => {
            if node.start_byte() < cursor
                && let Some(name) = node.child_by_field_name("name")
            {
                push_ident(name, LocalKind::Class, source, cursor, seen, out);
            }
        }
        "import_statement" => {
            if node.start_byte() < cursor {
                collect_import_idents(node, source, cursor, seen, out);
            }
        }
        "export_statement" => {
            if let Some(decl) = node.child_by_field_name("declaration") {
                collect_statement_bindings(decl, source, cursor, seen, out);
            }
        }
        _ => {}
    }
}

/// Recursively collects bound identifiers from a parameter list or destructuring pattern.
fn collect_pattern_idents(
    node: Node<'_>,
    kind: LocalKind,
    source: &[u8],
    cursor: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<LocalSymbol>,
) {
    match node.kind() {
        "identifier" | "shorthand_property_identifier_pattern" => {
            push_ident(node, kind, source, cursor, seen, out);
        }
        "pair_pattern" => {
            if let Some(value) = node.child_by_field_name("value") {
                collect_pattern_idents(value, kind, source, cursor, seen, out);
            }
        }
        "assignment_pattern" => {
            if let Some(left) = node.child_by_field_name("left") {
                collect_pattern_idents(left, kind, source, cursor, seen, out);
            }
        }
        "formal_parameters" | "object_pattern" | "array_pattern" | "rest_pattern" => {
            let mut walk = node.walk();
            for child in node.named_children(&mut walk) {
                collect_pattern_idents(child, kind, source, cursor, seen, out);
            }
        }
        _ => {}
    }
}

/// Collects bindings from `import foo, { a, b as c } from "..."` / `import * as ns from "..."`.
fn collect_import_idents(
    node: Node<'_>,
    source: &[u8],
    cursor: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<LocalSymbol>,
) {
    let mut walk = node.walk();
    for child in node.named_children(&mut walk) {
        match child.kind() {
            "import_clause" | "named_imports" => {
                collect_import_idents(child, source, cursor, seen, out);
            }
            "identifier" => {
                push_ident(child, LocalKind::Variable, source, cursor, seen, out);
            }
            "namespace_import" => {
                let mut inner = child.walk();
                for sub in child.named_children(&mut inner) {
                    if sub.kind() == "identifier" {
                        push_ident(sub, LocalKind::Variable, source, cursor, seen, out);
                    }
                }
            }
            "import_specifier" => {
                let target = child
                    .child_by_field_name("alias")
                    .or_else(|| child.child_by_field_name("name"));
                if let Some(ident) = target {
                    push_ident(ident, LocalKind::Variable, source, cursor, seen, out);
                }
            }
            _ => {}
        }
    }
}

fn push_ident(
    node: Node<'_>,
    kind: LocalKind,
    source: &[u8],
    cursor: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<LocalSymbol>,
) {
    if node.start_byte() <= cursor && cursor <= node.end_byte() {
        return;
    }
    let Ok(name) = node.utf8_text(source) else {
        return;
    };
    if name.is_empty() || !seen.insert(name.to_string()) {
        return;
    }
    out.push(LocalSymbol {
        name: name.to_string(),
        kind,
    });
}

// --- lightweight JS standard built-ins -------------------------------------------------------

/// Kind of a standard JavaScript built-in entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinKind {
    /// A namespace or constructor object with static members (such as `JSON` or `Math`).
    Object,
    /// A callable function or constructor (such as `JSON.parse` or `encodeURIComponent`).
    Function,
}

/// One standard JavaScript global or static member offered in script completions.
#[derive(Debug, Clone, Copy)]
pub struct JsBuiltin {
    /// Identifier name as written in JavaScript.
    pub name: &'static str,
    /// Object or function.
    pub kind: BuiltinKind,
    /// Optional call signature (such as `parse(text)`).
    pub signature: Option<&'static str>,
    /// Short English description.
    pub doc: &'static str,
    /// Static members available after `.`.
    pub members: &'static [JsBuiltin],
}

impl JsBuiltin {
    const fn object(name: &'static str, doc: &'static str, members: &'static [JsBuiltin]) -> Self {
        Self {
            name,
            kind: BuiltinKind::Object,
            signature: None,
            doc,
            members,
        }
    }

    const fn func(name: &'static str, signature: &'static str, doc: &'static str) -> Self {
        Self {
            name,
            kind: BuiltinKind::Function,
            signature: Some(signature),
            doc,
            members: &[],
        }
    }

    /// Looks up a static member by exact name.
    pub fn member(&self, name: &str) -> Option<&'static JsBuiltin> {
        self.members.iter().find(|member| member.name == name)
    }

    /// Whether this function takes no arguments.
    pub fn takes_no_arguments(&self) -> bool {
        self.signature
            .is_some_and(|signature| signature.ends_with("()"))
    }
}

/// Looks up a standard JS built-in global by exact name.
pub fn builtin(name: &str) -> Option<&'static JsBuiltin> {
    JS_BUILTINS.iter().find(|entry| entry.name == name)
}

const JSON_MEMBERS: &[JsBuiltin] = &[
    JsBuiltin::func("parse", "parse(text)", "Parses a JSON string into a value."),
    JsBuiltin::func(
        "stringify",
        "stringify(value, replacer?, space?)",
        "Serializes a JavaScript value to a JSON string.",
    ),
];

const OBJECT_MEMBERS: &[JsBuiltin] = &[
    JsBuiltin::func(
        "keys",
        "keys(obj)",
        "Returns an array of an object's own enumerable property names.",
    ),
    JsBuiltin::func(
        "values",
        "values(obj)",
        "Returns an array of an object's own enumerable property values.",
    ),
    JsBuiltin::func(
        "entries",
        "entries(obj)",
        "Returns an array of [key, value] pairs for an object's own properties.",
    ),
    JsBuiltin::func(
        "fromEntries",
        "fromEntries(entries)",
        "Transforms a list of [key, value] pairs into an object.",
    ),
    JsBuiltin::func(
        "assign",
        "assign(target, ...sources)",
        "Copies own enumerable properties from source objects to target.",
    ),
    JsBuiltin::func(
        "hasOwn",
        "hasOwn(obj, prop)",
        "Returns true if the object has the specified own property.",
    ),
];

const ARRAY_MEMBERS: &[JsBuiltin] = &[
    JsBuiltin::func(
        "isArray",
        "isArray(value)",
        "Returns true if the value is an Array.",
    ),
    JsBuiltin::func(
        "from",
        "from(iterable)",
        "Creates a new Array instance from an array-like or iterable object.",
    ),
];

const MATH_MEMBERS: &[JsBuiltin] = &[
    JsBuiltin::func(
        "floor",
        "floor(x)",
        "Returns the largest integer less than or equal to x.",
    ),
    JsBuiltin::func(
        "ceil",
        "ceil(x)",
        "Returns the smallest integer greater than or equal to x.",
    ),
    JsBuiltin::func("round", "round(x)", "Rounds x to the nearest integer."),
    JsBuiltin::func("trunc", "trunc(x)", "Returns the integer part of x."),
    JsBuiltin::func("abs", "abs(x)", "Returns the absolute value of x."),
    JsBuiltin::func(
        "min",
        "min(...values)",
        "Returns the smallest of the given numbers.",
    ),
    JsBuiltin::func(
        "max",
        "max(...values)",
        "Returns the largest of the given numbers.",
    ),
    JsBuiltin::func(
        "random",
        "random()",
        "Returns a pseudo-random number in [0, 1).",
    ),
];

const DATE_MEMBERS: &[JsBuiltin] = &[
    JsBuiltin::func(
        "now",
        "now()",
        "Returns the current Unix timestamp in milliseconds.",
    ),
    JsBuiltin::func(
        "parse",
        "parse(dateString)",
        "Parses a date string and returns milliseconds since the Unix epoch.",
    ),
    JsBuiltin::func(
        "UTC",
        "UTC(year, month)",
        "Returns milliseconds since the Unix epoch for a UTC date.",
    ),
];

const PROMISE_MEMBERS: &[JsBuiltin] = &[
    JsBuiltin::func(
        "all",
        "all(promises)",
        "Resolves when all promises resolve, or rejects on the first rejection.",
    ),
    JsBuiltin::func(
        "allSettled",
        "allSettled(promises)",
        "Resolves with an array describing the outcome of each promise.",
    ),
    JsBuiltin::func(
        "race",
        "race(promises)",
        "Settles as soon as any of the promises settles.",
    ),
    JsBuiltin::func(
        "resolve",
        "resolve(value)",
        "Returns a Promise resolved with the given value.",
    ),
    JsBuiltin::func(
        "reject",
        "reject(reason)",
        "Returns a Promise rejected with the given reason.",
    ),
];

const NUMBER_MEMBERS: &[JsBuiltin] = &[
    JsBuiltin::func("isNaN", "isNaN(value)", "Returns true if the value is NaN."),
    JsBuiltin::func(
        "isFinite",
        "isFinite(value)",
        "Returns true if the value is a finite number.",
    ),
    JsBuiltin::func(
        "isInteger",
        "isInteger(value)",
        "Returns true if the value is an integer.",
    ),
    JsBuiltin::func(
        "parseInt",
        "parseInt(text, radix?)",
        "Parses a string argument and returns an integer.",
    ),
    JsBuiltin::func(
        "parseFloat",
        "parseFloat(text)",
        "Parses a string argument and returns a floating-point number.",
    ),
];

const STRING_MEMBERS: &[JsBuiltin] = &[JsBuiltin::func(
    "fromCharCode",
    "fromCharCode(...codes)",
    "Returns a string created from UTF-16 code units.",
)];

const BUFFER_MEMBERS: &[JsBuiltin] = &[
    JsBuiltin::func(
        "from",
        "from(data, encoding?)",
        "Allocates a new Buffer from a string, array, or ArrayBuffer (Bun runtime).",
    ),
    JsBuiltin::func(
        "alloc",
        "alloc(size)",
        "Allocates a zero-filled Buffer of size bytes (Bun runtime).",
    ),
    JsBuiltin::func(
        "concat",
        "concat(list)",
        "Concatenates an array of Buffer or Uint8Array instances (Bun runtime).",
    ),
    JsBuiltin::func(
        "isBuffer",
        "isBuffer(value)",
        "Returns true if value is a Buffer (Bun runtime).",
    ),
];

const UINT8ARRAY_MEMBERS: &[JsBuiltin] = &[JsBuiltin::func(
    "from",
    "from(iterable)",
    "Creates a new Uint8Array from an array-like or iterable object.",
)];

/// Standard JavaScript built-ins offered during script editing.
pub static JS_BUILTINS: &[JsBuiltin] = &[
    JsBuiltin::object("JSON", "JSON parsing and serialization.", JSON_MEMBERS),
    JsBuiltin::object("Object", "JavaScript Object utilities.", OBJECT_MEMBERS),
    JsBuiltin::object("Array", "JavaScript Array utilities.", ARRAY_MEMBERS),
    JsBuiltin::object(
        "Math",
        "Mathematical functions and constants.",
        MATH_MEMBERS,
    ),
    JsBuiltin::object(
        "Date",
        "Date and time constructor and utilities.",
        DATE_MEMBERS,
    ),
    JsBuiltin::object(
        "Promise",
        "Asynchronous Promise utilities.",
        PROMISE_MEMBERS,
    ),
    JsBuiltin::object("Number", "Number helpers and parsing.", NUMBER_MEMBERS),
    JsBuiltin::object("String", "String constructor and helpers.", STRING_MEMBERS),
    JsBuiltin::object(
        "Buffer",
        "Binary Buffer utilities (Bun runtime).",
        BUFFER_MEMBERS,
    ),
    JsBuiltin::object(
        "Uint8Array",
        "Typed array of 8-bit unsigned integers.",
        UINT8ARRAY_MEMBERS,
    ),
    JsBuiltin::func(
        "encodeURIComponent",
        "encodeURIComponent(text)",
        "Encodes a URI component by escaping special characters.",
    ),
    JsBuiltin::func(
        "decodeURIComponent",
        "decodeURIComponent(text)",
        "Decodes a percent-encoded URI component.",
    ),
    JsBuiltin::func(
        "parseInt",
        "parseInt(text, radix?)",
        "Parses a string argument and returns an integer.",
    ),
    JsBuiltin::func(
        "parseFloat",
        "parseFloat(text)",
        "Parses a string argument and returns a floating-point number.",
    ),
    JsBuiltin::func(
        "isNaN",
        "isNaN(value)",
        "Determines whether a value is NaN.",
    ),
    JsBuiltin::func(
        "isFinite",
        "isFinite(value)",
        "Determines whether a value is a finite number.",
    ),
    JsBuiltin::func(
        "atob",
        "atob(data)",
        "Decodes a Base64-encoded string (Bun runtime).",
    ),
    JsBuiltin::func(
        "btoa",
        "btoa(text)",
        "Encodes a string to Base64 (Bun runtime).",
    ),
    JsBuiltin::func(
        "require",
        "require(id)",
        "Loads a local or node_modules package (Bun runtime).",
    ),
    JsBuiltin::object("TextEncoder", "Encodes UTF-8 strings into Uint8Array.", &[]),
    JsBuiltin::object("TextDecoder", "Decodes Uint8Array bytes into strings.", &[]),
    JsBuiltin::object("URL", "Parses and constructs URLs.", &[]),
    JsBuiltin::object(
        "URLSearchParams",
        "Builds and parses URL query strings.",
        &[],
    ),
    JsBuiltin::object("RegExp", "Regular expression constructor.", &[]),
    JsBuiltin::object(
        "Map",
        "Key-value collection preserving insertion order.",
        &[],
    ),
    JsBuiltin::object("Set", "Collection of unique values.", &[]),
    JsBuiltin::object("Error", "Standard error constructor.", &[]),
];

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn symbols_at(marked: &str) -> Vec<(String, LocalKind)> {
        let cursor = marked.find('|').expect("cursor marker");
        let text = marked.replacen('|', "", 1);
        local_symbols(&text, cursor)
            .into_iter()
            .map(|s| (s.name, s.kind))
            .collect()
    }

    #[test]
    fn extracts_variables_functions_classes_and_parameters_in_scope() {
        let syms = symbols_at(
            r#"
const apiKey = "k";
let count = 0;
class Client {}
const sign = (payload) => payload;
function handle(reqData, { token, user: alias }) {
    const [first, ...rest] = reqData;
    |
}
function hoistedHelper() {}
"#,
        );
        assert_eq!(
            syms,
            vec![
                ("first".into(), LocalKind::Variable),
                ("rest".into(), LocalKind::Variable),
                ("reqData".into(), LocalKind::Parameter),
                ("token".into(), LocalKind::Parameter),
                ("alias".into(), LocalKind::Parameter),
                ("handle".into(), LocalKind::Function),
                ("apiKey".into(), LocalKind::Variable),
                ("count".into(), LocalKind::Variable),
                ("Client".into(), LocalKind::Class),
                ("sign".into(), LocalKind::Function),
                ("hoistedHelper".into(), LocalKind::Function),
            ]
        );
    }

    #[test]
    fn hides_bindings_from_closed_sibling_blocks_and_declarations_after_cursor() {
        let syms = symbols_at(
            r#"
if (true) {
    const hiddenInside = 1;
}
const visibleBefore = 2;
|
const declaredAfter = 3;
"#,
        );
        assert_eq!(syms, vec![("visibleBefore".into(), LocalKind::Variable)]);
    }

    #[test]
    fn extracts_for_catch_import_and_recovers_while_typing() {
        let syms = symbols_at(
            r#"
import crypto, { createHmac as hmac } from "crypto";
try {
    for (const item of items) {
        it|
    }
} catch (err) {
    er|
}
"#,
        );
        // First cursor only (inside `for` block).
        assert_eq!(
            syms,
            vec![
                ("item".into(), LocalKind::Variable),
                ("crypto".into(), LocalKind::Variable),
                ("hmac".into(), LocalKind::Variable),
            ]
        );

        let catch_syms = symbols_at(
            r#"
try {
    doWork();
} catch (err) {
    er|
}
"#,
        );
        assert_eq!(catch_syms, vec![("err".into(), LocalKind::Variable)]);
    }

    #[test]
    fn excludes_identifier_currently_being_typed() {
        let syms = symbols_at("const myToken|");
        assert!(syms.is_empty());
    }

    #[test]
    fn builtins_have_no_em_dashes() {
        fn walk(entry: &JsBuiltin) {
            assert!(!entry.doc.contains('\u{2014}'), "{}", entry.name);
            entry.members.iter().for_each(walk);
        }
        JS_BUILTINS.iter().for_each(walk);
    }
}
