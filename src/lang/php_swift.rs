//! Native tree-sitter frontends. Scope and receiver evidence come from the parse
//! tree, not a project runtime, toolchain, or guessed global method name.
use super::{
    CancelledError, ParseControl, make_symbol_id, node_span, node_text, parse_failure_to_anyhow,
    parse_with_control,
};
use crate::ir::IrFunc;
use crate::model::{EdgeKind, FileExtract, Language, RawRef, Symbol, SymbolKind, Visibility};
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};
use tree_sitter::{Node, Parser};

use std::rc::Rc;
mod ir;

fn children(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut cursor = n.walk();
    let mut available = cursor.goto_first_child();
    std::iter::from_fn(move || {
        while available {
            let node = cursor.node();
            available = cursor.goto_next_sibling();
            if node.is_named() {
                return Some(node);
            }
        }
        None
    })
}
fn field<'a>(n: Node<'a>, name: &str) -> Option<Node<'a>> {
    n.child_by_field_name(name)
}
fn swift_module(file: &str) -> String {
    let parts: Vec<_> = file.split('/').collect();
    parts
        .windows(3)
        .find(|p| matches!(p[0], "Sources" | "Tests"))
        .map_or("", |p| p[1])
        .to_owned()
}

pub(super) fn extract(
    rel_path: &str,
    src: &str,
    blake3_hex: String,
    lang: Language,
    control: ParseControl<'_>,
) -> Result<FileExtract> {
    let mut parser = Parser::new();
    parser.set_language(&match lang {
        Language::Php => tree_sitter_php::LANGUAGE_PHP.into(),
        _ => tree_sitter_swift::LANGUAGE.into(),
    })?;
    let tree = parse_with_control(&mut parser, src, control)
        .map_err(|e| parse_failure_to_anyhow(e, lang.as_str(), rel_path, control))?;
    let root = tree.root_node();
    let path = Path::new(rel_path);
    let name = path
        .file_name()
        .and_then(|x| x.to_str())
        .unwrap_or(rel_path);
    let test = rel_path
        .split('/')
        .any(|x| matches!(x, "Tests" | "tests" | "test"))
        || name.ends_with("Test.php")
        || name.ends_with("Tests.swift");
    let package = if lang == Language::Swift {
        swift_module(rel_path)
    } else {
        String::new()
    };
    let mut state = Extractor {
        lang,
        src,
        file: rel_path,
        test,
        control,
        module: &package,
        bases: HashMap::new(),
        ids: HashSet::new(),
        symbols: Vec::new(),
        refs: Vec::new(),
        ir_funcs: Vec::new(),
        imports: Vec::new(),
    };
    let owner = state.declare(
        root,
        name,
        name,
        SymbolKind::Script,
        Visibility::Internal,
        true,
    );
    let mut scope = Scope {
        owner,
        ..Scope::default()
    };
    state.sequence(root, &mut scope);
    if control.is_cancelled() {
        return Err(CancelledError.into());
    }
    let Extractor {
        symbols,
        refs,
        ir_funcs,
        imports,
        bases,
        ..
    } = state;
    Ok(FileExtract {
        file: rel_path.to_string(),
        lang,
        blake3: blake3_hex,
        package_or_module: package,
        is_test_file: test,
        is_generated: false,
        imports,
        symbols,
        refs,
        bridges: vec![],
        ir_funcs,
        interface_methods: std::collections::HashMap::new(),
        embedded_types: bases,
        struct_fields: std::collections::HashMap::new(),
        func_return_types: std::collections::HashMap::new(),
        trait_impls: Vec::new(),
        impl_macros: Vec::new(),
        cfg_gated_symbols: std::collections::HashMap::new(),
        go_build_tags: Vec::new(),
        go_blank_var_assertions: Vec::new(),
        go_method_signatures: Default::default(),
        type_aliases: std::collections::HashMap::new(),
        rust_uses: Vec::new(),
        rust_mod_paths: Vec::new(),
        rust_macro_defs: std::collections::HashMap::new(),
        rust_top_level_macros: Vec::new(),
        symbol_mod_scopes: std::collections::HashMap::new(),
        func_callback_params: std::collections::HashMap::new(),
        ts_star_reexports: Vec::new(),
        wails_binds: Vec::new(),
        total_lines: src.lines().count().max(1),
        doc_refs: Vec::new(),
        doc_units: Vec::new(),
        md_imports: vec![],
    })
}
#[derive(Clone, Default)]
struct Scope {
    owner: String,
    ns: String,
    ty: String,
    parent_type: Option<String>,
    locals: HashSet<String>,
    in_func: bool,
    types: HashMap<String, String>,
    // PHP aliases have separate function/type namespaces.
    aliases: Rc<HashMap<(bool, String), String>>,
}
impl Scope {
    fn php_name(&self, raw: &str, func: bool) -> String {
        if let Some(abs) = raw.strip_prefix('\\') {
            return abs.to_owned();
        }
        let (first, rest) = raw.split_once('\\').map_or((raw, ""), |(a, b)| (a, b));
        if let Some(alias) = self
            .aliases
            .get(&(func && rest.is_empty(), first.to_ascii_lowercase()))
        {
            return if rest.is_empty() {
                alias.clone()
            } else {
                format!("{alias}\\{rest}")
            };
        }
        let raw = raw.strip_prefix("namespace\\").unwrap_or(raw);
        if self.ns.is_empty() {
            raw.into()
        } else {
            format!("{}\\{raw}", self.ns)
        }
    }
}
struct Extractor<'a> {
    src: &'a str,
    file: &'a str,
    lang: Language,
    test: bool,
    module: &'a str,
    control: ParseControl<'a>,
    bases: HashMap<String, Vec<String>>,
    ids: HashSet<String>,
    symbols: Vec<Symbol>,
    refs: Vec<RawRef>,
    ir_funcs: Vec<IrFunc>,
    imports: Vec<String>,
}
impl Extractor<'_> {
    fn txt(&self, n: Node<'_>) -> &str {
        node_text(n, self.src)
    }
    fn member(&self, owner: &str, name: &str) -> String {
        if owner.is_empty() {
            name.into()
        } else {
            format!(
                "{owner}{}{name}",
                if self.lang == Language::Php {
                    "::"
                } else {
                    "."
                }
            )
        }
    }
    fn declare(
        &mut self,
        n: Node<'_>,
        name: &str,
        qualified: &str,
        kind: SymbolKind,
        visibility: Visibility,
        entry: bool,
    ) -> String {
        let span = node_span(n, 0);
        let mut id = make_symbol_id(self.file, qualified, span.start_line);
        // Overloads may share a line. Keep IDs distinct, preserving line lookup.
        if !self.ids.insert(id.clone()) {
            id.push_str(&format!(":{}", n.start_position().column + 1));
        }
        self.symbols.push(Symbol {
            id: id.clone(),
            name: name.into(),
            qualified_name: qualified.into(),
            kind,
            lang: self.lang,
            file: self.file.into(),
            span,
            visibility,
            is_test: self.test,
            is_entrypoint: entry,
            is_dynamic_candidate: false,
            is_generated: false,
            package_or_module: self.module.into(),
        });
        id
    }
    fn add_ref(
        &mut self,
        n: Node<'_>,
        s: &Scope,
        target: String,
        kind: EdgeKind,
        qualifier: Option<String>,
    ) {
        if !target.is_empty() {
            self.refs.push(RawRef {
                from_symbol_id: s.owner.clone(),
                target_name: target,
                kind,
                qualifier,
                line: n.start_position().row + 1,
                receiver_chain: None,
            });
        }
    }
    fn sequence(&mut self, n: Node<'_>, s: &mut Scope) {
        for c in children(n) {
            if self.control.is_cancelled() {
                return;
            }
            if c.kind() == "namespace_definition" {
                let ns = field(c, "name")
                    .map(|x| self.txt(x).to_owned())
                    .unwrap_or_default();
                if let Some(body) = field(c, "body") {
                    self.sequence(
                        body,
                        &mut Scope {
                            ns,
                            owner: s.owner.clone(),
                            ..Scope::default()
                        },
                    )
                } else {
                    s.ns = ns;
                    s.aliases = Rc::default();
                }
            } else if c.kind() == "namespace_use_declaration" {
                let prefix = children(c)
                    .find(|x| x.kind() == "namespace_name")
                    .map(|x| self.txt(x).to_owned())
                    .unwrap_or_default();
                let group = children(c).find(|x| x.kind() == "namespace_use_group");
                for clause in
                    children(group.unwrap_or(c)).filter(|x| x.kind() == "namespace_use_clause")
                {
                    if let Some(target) = children(clause)
                        .find(|x| matches!(x.kind(), "qualified_name" | "name" | "namespace_name"))
                    {
                        let raw = self.txt(target).trim_start_matches('\\');
                        let full = if prefix.is_empty() {
                            raw.into()
                        } else {
                            format!("{prefix}\\{raw}")
                        };
                        let alias = field(clause, "alias")
                            .map(|x| self.txt(x))
                            .unwrap_or_else(|| raw.rsplit('\\').next().unwrap_or(raw))
                            .to_ascii_lowercase();
                        let func = [clause, c]
                            .iter()
                            .filter_map(|x| field(*x, "type"))
                            .any(|x| self.txt(x) == "function");
                        Rc::make_mut(&mut s.aliases).insert((func, alias), full);
                    }
                }
            } else {
                self.visit(c, s)
            }
        }
    }
    fn visit(&mut self, n: Node<'_>, s: &Scope) {
        if self.control.is_cancelled() {
            return;
        }
        let php = self.lang == Language::Php;
        let first = n.named_child(0);
        let kind = n.kind();
        if kind == "import_declaration" && !php {
            if let Some(target) = children(n).find(|x| x.kind() == "identifier") {
                let module = self.txt(target).split('.').next().unwrap_or("").to_string();
                self.imports.push(module);
            }
            return;
        }
        if kind == "enum_entry" {
            let mut cursor = n.walk();
            for variant in n.children_by_field_name("name", &mut cursor) {
                let name = self.txt(variant).to_owned();
                self.declare(
                    variant,
                    &name,
                    &self.member(&s.ty, &name),
                    SymbolKind::Variant,
                    Visibility::Internal,
                    false,
                );
            }
            for child in children(n) {
                self.visit(child, s);
            }
            return;
        }
        if !php && kind == "statements" {
            let mut block = s.clone();
            for st in children(n) {
                self.visit(st, &block);
                if st.kind() == "property_declaration"
                    && let Some(name) = field(st, "name").and_then(|p| field(p, "bound_identifier"))
                {
                    let key = self.txt(name).to_string();
                    block.locals.insert(key.clone());
                    // Always clear any outer type binding so shadowing cannot reuse it.
                    block.types.remove(&key);
                    if let Some(t) = children(st)
                        .find(|x| x.kind() == "type_annotation")
                        .and_then(|ann| field(ann, "type").or_else(|| field(ann, "name")))
                    {
                        let value = self.txt(t);
                        if !value.contains(['?', '<', '|', '&', '[', ' ']) {
                            block.types.insert(key, value.into());
                        }
                    }
                }
            }
            return;
        }
        let decl = match kind {
            "class_declaration"
                if field(n, "declaration_kind").is_some_and(|x| self.txt(x) == "extension") =>
            {
                if let (Some(name), Some(body)) = (field(n, "name"), field(n, "body")) {
                    let mut inner = s.clone();
                    inner.ty = self.txt(name).into();
                    self.sequence(body, &mut inner);
                }
                return;
            }
            "class_declaration" => Some(match field(n, "declaration_kind").map(|x| self.txt(x)) {
                Some("struct") => SymbolKind::Struct,
                Some("enum") => SymbolKind::Enum,
                _ => SymbolKind::Type,
            }),
            "protocol_declaration" | "interface_declaration" => Some(SymbolKind::Interface),
            "enum_declaration" => Some(SymbolKind::Enum),
            "trait_declaration" => Some(SymbolKind::Trait),
            "typealias_declaration" => Some(SymbolKind::Type),
            "function_definition" | "function_declaration" | "protocol_function_declaration" => {
                Some(if s.ty.is_empty() || s.in_func {
                    SymbolKind::Function
                } else {
                    SymbolKind::Method
                })
            }
            "method_declaration" | "init_declaration" | "deinit_declaration" => {
                Some(SymbolKind::Method)
            }
            "enum_case" => Some(SymbolKind::Variant),
            "const_element" => Some(SymbolKind::Const),
            "property_element" => Some(SymbolKind::Field),
            "property_declaration" | "protocol_property_declaration" if !php && !s.in_func => {
                Some(if s.ty.is_empty() {
                    SymbolKind::Var
                } else {
                    SymbolKind::Field
                })
            }
            _ => None,
        };
        if let Some(k) = decl {
            let raw = match kind {
                "init_declaration" => "init",
                "deinit_declaration" => "deinit",
                _ => field(n, "name")
                    .or(first)
                    .map(|x| self.txt(x))
                    .unwrap_or("")
                    .trim_start_matches('$'),
            }
            .to_owned();
            if !raw.is_empty() {
                let q = if !s.ty.is_empty() {
                    self.member(&s.ty, &raw)
                } else if php && !s.ns.is_empty() {
                    format!("{}\\{raw}", s.ns)
                } else {
                    raw.clone()
                };
                let vis = visibility(n, self.src, php);
                let main_type =
                    !php && kind == "class_declaration" && has_main_attribute(n, self.src);
                let main_owner = !php
                    && n.parent()
                        .and_then(|p| p.parent())
                        .is_some_and(|p| has_main_attribute(p, self.src));
                let main_method = main_owner && raw == "main";
                let main_body = main_owner
                    && kind == "property_declaration"
                    && raw == "body"
                    && field(n, "computed_value").is_some()
                    && n.parent()
                        .and_then(|p| p.parent())
                        .is_some_and(|p| has_app_conformance(p, self.src));
                let id = self.declare(n, &raw, &q, k, vis, main_type || main_method || main_body);
                let mut inner = s.clone();
                inner.owner = id.clone();
                if matches!(k, SymbolKind::Method | SymbolKind::Function) {
                    inner.in_func = true;
                    let params = parameters(n, php);
                    let mut names = Vec::new();
                    for p in params {
                        if let Some(name) = field(p, "name") {
                            let key = self.txt(name).to_string();
                            inner.locals.insert(key.clone());
                            let typ = field(p, "type")
                                .or_else(|| children(p).find(|x| x.kind() == "user_type"));
                            if let Some(t) = typ {
                                let value = self.txt(t);
                                if !value.contains(['?', '<', '|', '&', '[', ' ']) {
                                    inner.types.insert(
                                        key.clone(),
                                        if php {
                                            s.php_name(value, false)
                                        } else {
                                            value.into()
                                        },
                                    );
                                }
                            }
                            names.push(key);
                        }
                    }
                    if let Some(body) = field(n, "body") {
                        self.ir_funcs.push(IrFunc {
                            symbol_id: id,
                            name: q,
                            file: self.file.into(),
                            lang: self.lang,
                            span: node_span(n, 0),
                            params: names,
                            body: ir::lower(body, self.src),
                            is_doc_fence: false,
                            is_test: self.test,
                        });
                    }
                    if !s.ty.is_empty() {
                        self.add_ref(n, &inner, s.ty.clone(), EdgeKind::TypeRef, None);
                    }
                } else if matches!(
                    k,
                    SymbolKind::Type
                        | SymbolKind::Interface
                        | SymbolKind::Struct
                        | SymbolKind::Enum
                        | SymbolKind::Trait
                ) {
                    inner.ty = q;
                    inner.parent_type = if php {
                        children(n)
                            .find(|x| x.kind() == "base_clause")
                            .and_then(|x| x.named_child(0))
                            .map(|t| s.php_name(self.txt(t), false))
                    } else {
                        None
                    };
                    if let Some(base) = &inner.parent_type {
                        self.bases.insert(inner.owner.clone(), vec![base.clone()]);
                    }
                }
                self.sequence(n, &mut inner);
                return;
            }
        }
        match kind {
            "function_call_expression" => {
                if let Some(f) = field(n, "function")
                    .filter(|x| matches!(x.kind(), "name" | "qualified_name" | "relative_name"))
                {
                    let raw = self.txt(f);
                    let q = s.php_name(raw, true);
                    let fallback = (!s.ns.is_empty()
                        && !raw.contains('\\')
                        && !s.aliases.contains_key(&(true, raw.to_ascii_lowercase())))
                    .then(|| raw.to_owned());
                    self.add_ref(f, s, q, EdgeKind::Calls, fallback);
                }
            }
            "object_creation_expression" => {
                if let Some(t) = first
                    .filter(|x| matches!(x.kind(), "name" | "qualified_name" | "relative_name"))
                {
                    let name = s.php_name(self.txt(t), false);
                    self.add_ref(t, s, name.clone(), EdgeKind::TypeRef, None);
                    self.add_ref(
                        t,
                        s,
                        self.member(&name, "__construct"),
                        EdgeKind::Calls,
                        None,
                    );
                }
            }
            "scoped_call_expression"
            | "member_call_expression"
            | "nullsafe_member_call_expression"
            | "member_access_expression"
            | "nullsafe_member_access_expression" => {
                if let (Some(obj), Some(method)) = (
                    field(n, "scope").or_else(|| field(n, "object")),
                    field(n, "name").filter(|x| x.kind() == "name"),
                ) {
                    let receiver = self.txt(obj);
                    let ty = match receiver.to_ascii_lowercase().as_str() {
                        "self" => Some(s.ty.clone()),
                        _ if receiver == "$this" => Some(s.ty.clone()),
                        "parent" => s.parent_type.clone(),
                        "static" => None,
                        _ if matches!(obj.kind(), "name" | "qualified_name" | "relative_name") => {
                            Some(s.php_name(receiver, false))
                        }
                        _ => s.types.get(receiver).cloned(),
                    };
                    if let Some(ty) = ty.filter(|x| !x.is_empty()) {
                        self.add_ref(
                            n,
                            s,
                            self.member(&ty, self.txt(method)),
                            if kind.ends_with("access_expression") {
                                EdgeKind::FieldRead
                            } else {
                                EdgeKind::Calls
                            },
                            None,
                        );
                    }
                }
            }
            "call_expression" if !php => {
                if let Some(callee) = first.map(swift_callee) {
                    let target = match callee.kind() {
                        "simple_identifier" => Some(self.txt(callee).to_owned()),
                        "navigation_expression" => field(callee, "target")
                            .zip(field(callee, "suffix").and_then(|x| field(x, "suffix")))
                            .and_then(|(obj, m)| {
                                let raw = self.txt(obj);
                                let ty = match raw {
                                    "Self" | "self" => Some(s.ty.as_str()),
                                    _ => s.types.get(raw).map(String::as_str).or_else(|| {
                                        raw.chars()
                                            .next()
                                            .is_some_and(char::is_uppercase)
                                            .then_some(raw)
                                    }),
                                }?;
                                (!ty.is_empty()).then(|| self.member(ty, self.txt(m)))
                            }),
                        _ => None,
                    };
                    if let Some(t) = target {
                        if callee.kind() == "simple_identifier"
                            && t.chars().next().is_some_and(char::is_uppercase)
                        {
                            self.add_ref(n, s, self.member(&t, "init"), EdgeKind::Calls, None);
                        }
                        let local = (callee.kind() == "simple_identifier" && !s.ty.is_empty())
                            .then(|| self.member(&s.ty, &t));
                        if let Some(local) = local {
                            self.add_ref(n, s, local, EdgeKind::Calls, Some(t))
                        } else {
                            self.add_ref(n, s, t, EdgeKind::Calls, None);
                        }
                    }
                }
            }
            "navigation_expression" if !php => {
                if let (Some(obj), Some(prop)) = (
                    field(n, "target"),
                    field(n, "suffix").and_then(|x| field(x, "suffix")),
                ) {
                    let recv = self.txt(obj);
                    let owner = if matches!(recv, "self" | "Self") {
                        Some(s.ty.as_str())
                    } else {
                        s.types.get(recv).map(String::as_str).or_else(|| {
                            recv.chars()
                                .next()
                                .is_some_and(char::is_uppercase)
                                .then_some(recv)
                        })
                    };
                    let called = n.parent().is_some_and(|p| {
                        p.kind() == "call_expression" && p.named_child(0) == Some(n)
                    });
                    if !called && let Some(owner) = owner.filter(|t| !t.is_empty()) {
                        self.add_ref(
                            n,
                            s,
                            self.member(owner, self.txt(prop)),
                            EdgeKind::FieldRead,
                            None,
                        );
                    }
                }
            }
            "simple_identifier" if !php => {
                // Only value positions: declaration names, labels, imports, binding
                // patterns, and the suffix of `other.member` aren't bare reads.
                if let Some(p) = n.parent() {
                    let value = field(p, "value") == Some(n)
                        || field(p, "result") == Some(n)
                        || field(p, "lhs") == Some(n)
                        || field(p, "rhs") == Some(n)
                        || field(p, "condition") == Some(n)
                        || field(p, "target") == Some(n)
                        || matches!(
                            p.kind(),
                            "statements" | "tuple_expression" | "array_literal"
                        );
                    let name = self.txt(n).to_owned();
                    if value && !s.locals.contains(&name) {
                        let target = self.member(&s.ty, &name);
                        self.add_ref(
                            n,
                            s,
                            target,
                            EdgeKind::FieldRead,
                            (!s.ty.is_empty()).then_some(name),
                        );
                    }
                }
            }
            "named_type" | "user_type" => {
                let name = self.txt(n);
                let target = if php {
                    s.php_name(name, false)
                } else {
                    name.into()
                };
                self.add_ref(n, s, target, EdgeKind::TypeRef, None);
            }
            "class_interface_clause" | "base_clause" => {
                for t in children(n) {
                    self.add_ref(
                        t,
                        s,
                        s.php_name(self.txt(t), false),
                        EdgeKind::Implements,
                        None,
                    );
                }
            }
            _ => (),
        }
        for c in children(n) {
            self.visit(c, s);
        }
    }
}
// The Swift grammar can attach a trailing call suffix to the whole binary
// expression (e.g. a() + b()). Parenthesized callable expressions remain distinct.
fn has_main_attribute(n: Node<'_>, src: &str) -> bool {
    children(n)
        .filter(|m| m.kind() == "modifiers")
        .any(|m| children(m).any(|a| node_text(a, src) == "@main"))
}
fn has_app_conformance(n: Node<'_>, src: &str) -> bool {
    children(n)
        .filter(|c| c.kind() == "inheritance_specifier")
        .filter_map(|c| field(c, "inherits_from"))
        .any(|t| {
            let name = node_text(t, src);
            name == "App" || name.ends_with(".App")
        })
}
fn swift_callee(mut n: Node<'_>) -> Node<'_> {
    while field(n, "op").is_some()
        && let Some(rhs) = field(n, "rhs")
    {
        n = rhs;
    }
    n
}
fn parameters(n: Node<'_>, php: bool) -> Vec<Node<'_>> {
    children(if php {
        field(n, "parameters").unwrap_or(n)
    } else {
        n
    })
    .filter(|x| {
        matches!(
            x.kind(),
            "simple_parameter"
                | "variadic_parameter"
                | "property_promotion_parameter"
                | "parameter"
        )
    })
    .collect()
}
fn visibility(n: Node<'_>, src: &str, php: bool) -> Visibility {
    let vis = children(n)
        .find_map(|x| match x.kind() {
            "visibility_modifier" => Some(x),
            "modifiers" => children(x).find(|v| v.kind() == "visibility_modifier"),
            _ => None,
        })
        .map(|v| node_text(v, src));
    match vis {
        Some("private" | "fileprivate") => Visibility::Private,
        Some("public" | "open") => Visibility::Public,
        None if php => Visibility::Public,
        _ => Visibility::Internal,
    }
}
