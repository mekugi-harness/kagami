//! Lower equivalent constructs to the shared IR; preserve unknown syntax as
//! opaque source rather than treating arbitrary unsupported bodies as equal.
use super::{children, field};
use crate::{
    ir::IrNode as I,
    lang::{literal_node, map_binop, node_text},
};
use tree_sitter::Node;
pub(super) fn lower(n: Node<'_>, src: &str) -> I {
    let sub = |c| lower(c, src);
    let bx = |c| Box::new(sub(c));
    let raw = || node_text(n, src);
    let opaque = || I::Opaque(raw().into());
    let first = n.named_child(0);
    match n.kind() {
        "function_body"
        | "else_clause"
        | "expression_statement"
        | "parenthesized_expression"
        | "argument"
        | "value_argument" => field(n, "value").or(first).map_or_else(opaque, sub),
        "compound_statement" | "statements" => {
            I::Seq(children(n).filter(|x| !x.is_extra()).map(sub).collect())
        }
        "control_transfer_statement" | "return_statement" => match n.child(0).map(|x| x.kind()) {
            Some("break") => I::Break,
            Some("continue") => I::Continue,
            Some("return") => I::Return(field(n, "result").or(first).map(bx)),
            _ => opaque(),
        },
        "lambda_literal" => I::Seq(children(n).filter(|x| !x.is_extra()).map(sub).collect()),
        "while_statement" => {
            let body = field(n, "body").or_else(|| children(n).find(|x| x.kind() == "statements"));
            if let (Some(c), Some(body)) = (field(n, "condition"), body) {
                I::Loop {
                    kind: crate::ir::LoopKind::While { cond: bx(c) },
                    var: None,
                    body: bx(body),
                }
            } else {
                opaque()
            }
        }
        "property_declaration" => match (field(n, "name"), field(n, "value")) {
            (Some(name), Some(value)) => I::Assign {
                dst: node_text(name, src).into(),
                val: bx(value),
            },
            _ => opaque(),
        },
        "if_statement" => {
            let mut bodies = children(n).filter(|x| x.kind() == "statements");
            let cond = field(n, "condition");
            let then = field(n, "body").or_else(|| bodies.next());
            let mut cursor = n.walk();
            let alts: Vec<_> = n
                .children_by_field_name("alternative", &mut cursor)
                .collect();
            let else_br = if !alts.is_empty() {
                alts.into_iter()
                    .rev()
                    .fold(None, |acc, alt| match alt.kind() {
                        "else_if_clause" => {
                            let c = field(alt, "condition");
                            let t = field(alt, "body");
                            if let (Some(c), Some(t)) = (c, t) {
                                Some(Box::new(I::Branch {
                                    cond: bx(c),
                                    then_br: bx(t),
                                    else_br: acc,
                                }))
                            } else {
                                Some(bx(alt))
                            }
                        }
                        "else_clause" => {
                            Some(Box::new(field(alt, "body").map_or_else(opaque, sub)))
                        }
                        _ => Some(bx(alt)),
                    })
            } else {
                bodies
                    .next()
                    .or_else(|| children(n).find(|x| x.kind() == "if_statement"))
                    .map(bx)
            };
            if let (Some(c), Some(t)) = (cond, then) {
                I::Branch {
                    cond: bx(c),
                    then_br: bx(t),
                    else_br,
                }
            } else {
                opaque()
            }
        }
        "variable_name" | "simple_identifier" | "name" => I::Var(raw().to_owned()),
        "integer"
        | "float"
        | "integer_literal"
        | "real_literal"
        | "boolean"
        | "boolean_literal"
        | "null"
        | "nil"
        | "string"
        | "line_string_literal" => literal_node(raw()),
        "assignment_expression" | "assignment" => {
            if let (Some(l), Some(r)) = (
                field(n, "left").or_else(|| field(n, "target")),
                field(n, "right").or_else(|| field(n, "result")),
            ) {
                I::Assign {
                    dst: node_text(l, src).into(),
                    val: bx(r),
                }
            } else {
                opaque()
            }
        }
        "function_call_expression"
        | "call_expression"
        | "member_call_expression"
        | "nullsafe_member_call_expression"
        | "scoped_call_expression" => {
            let callee = field(n, "function").or_else(|| field(n, "name")).or(first);
            // Kagami calls have a textual callee. Include the receiver expression
            // as the leading operand so fluent chains retain every call.
            let mut args: Vec<_> = field(n, "object")
                .or_else(|| field(n, "scope"))
                .into_iter()
                .map(sub)
                .collect();
            if let Some(a) = field(n, "arguments") {
                args.extend(children(a).filter(|x| !x.is_extra()).map(sub));
            } else if let Some(suffix) = children(n).find(|x| x.kind() == "call_suffix") {
                for a in children(suffix).filter(|x| !x.is_extra()) {
                    if a.kind() == "value_arguments" {
                        args.extend(children(a).filter(|x| !x.is_extra()).map(sub));
                    } else {
                        args.push(sub(a));
                    }
                }
            }
            if let Some(c) = callee {
                let target = if n.kind() == "call_expression" {
                    super::swift_callee(c)
                } else {
                    c
                };
                let call = I::Call {
                    callee: node_text(target, src).into(),
                    args,
                };
                if target != c {
                    fn attach(node: Node<'_>, target: Node<'_>, call: I, src: &str) -> I {
                        if node == target {
                            return call;
                        }
                        match (field(node, "lhs"), field(node, "op"), field(node, "rhs")) {
                            (Some(l), Some(op), Some(r)) => I::BinOp {
                                lhs: Box::new(lower(l, src)),
                                op: map_binop(node_text(op, src)),
                                rhs: Box::new(attach(r, target, call, src)),
                            },
                            _ => I::Opaque(node_text(node, src).into()),
                        }
                    }
                    attach(c, target, call, src)
                } else {
                    call
                }
            } else {
                opaque()
            }
        }
        _ => {
            if let (Some(l), Some(o), Some(r)) = (
                field(n, "lhs").or_else(|| field(n, "left")),
                field(n, "op").or_else(|| field(n, "operator")),
                field(n, "rhs").or_else(|| field(n, "right")),
            ) {
                I::BinOp {
                    op: map_binop(node_text(o, src)),
                    lhs: bx(l),
                    rhs: bx(r),
                }
            } else {
                opaque()
            }
        }
    }
}
