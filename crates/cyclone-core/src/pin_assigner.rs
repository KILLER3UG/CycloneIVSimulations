//! Smart pin assigner.
//!
//! Entity interfaces come from the real `vhdl_lang` AST (via
//! [`crate::elaboration`]) or the tokenized Verilog extractor; behavioural
//! roles are inferred from the HDL statements (clock edges, reset clears,
//! 7-segment literals, one-hot digit scans, audio-rate toggles, UART dividers,
//! peripheral names). Every pin pool, device part, family and IO standard comes
//! from [`BoardProfile`] — no board literals live here.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use vhdl_lang::ast::{
    AnyDesignUnit, AnyPrimaryUnit, AnySecondaryUnit, AssignmentRightHand, Choice,
    ConcurrentStatement, ConditionalExpression, Declaration, ElementAssociation, Expression,
    Literal, Name, Operator, SequentialStatement, Target, Waveform,
};

use crate::board::{BoardProfile, PinEntry};
use crate::board_map::pins_for_role;
use crate::elaboration::{elaborate, ElaboratedEntity, ElaborationOptions, PortDirection};
use crate::qsf::merge_assignments;
use crate::sim_batch::extract_verilog;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PinAssignment {
    pub node: String,
    pub pin: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PortDecision {
    pub port: String,
    pub direction: String,
    pub width: usize,
    pub role: String,
    pub confidence: String,
    pub reason: String,
    pub pins: Vec<PinAssignment>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PinAssignResult {
    pub ok: bool,
    pub top: Option<String>,
    pub ports: Vec<PortDecision>,
    pub assignments: BTreeMap<String, String>,
    pub unassigned: Vec<Value>,
    pub warnings: Vec<String>,
    pub needs_review: Vec<String>,
}

impl PinAssignResult {
    /// Human/agent-readable report (mirrors `format_report` in Python).
    pub fn report(&self) -> String {
        if !self.ok {
            return format!("error: {}", self.warnings.join("; "));
        }
        let mut rows = vec![format!("Top-level entity: {}", self.top.clone().unwrap_or_default()), String::new()];
        for port in &self.ports {
            let pins = if port.pins.is_empty() {
                "(none)".to_owned()
            } else {
                port.pins
                    .iter()
                    .map(|p| format!("{}->{}", p.node, p.pin))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            rows.push(format!("[{:<6}] {:<16} {:<9} {}", port.confidence, port.port, port.role, pins));
            rows.push(format!("           why: {}", port.reason));
        }
        for warning in &self.warnings {
            rows.push(format!("warning: {warning}"));
        }
        if !self.needs_review.is_empty() {
            rows.push(format!(
                "review: {} (check in Pin Planner)",
                self.needs_review.join(", ")
            ));
        }
        rows.join("\n")
    }
}

#[derive(Debug, Clone, Default)]
pub struct PinAssignOptions {
    pub top: Option<String>,
    /// Safe default: keep every existing manual `.qsf` lock.
    pub only_missing: bool,
    pub existing: BTreeMap<String, String>,
}

impl PinAssignOptions {
    pub fn safe() -> Self {
        PinAssignOptions { only_missing: true, ..Default::default() }
    }
}

fn strip_comments(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut block = false;
    for line in code.lines() {
        let mut line_out = String::new();
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if block {
                if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '/' {
                    block = false;
                    i += 2;
                } else {
                    i += 1;
                }
            } else if i + 1 < chars.len() && chars[i] == '/' && chars[i + 1] == '*' {
                block = true;
                i += 2;
            } else if i + 1 < chars.len()
                && ((chars[i] == '-' && chars[i + 1] == '-') || (chars[i] == '/' && chars[i + 1] == '/'))
            {
                break;
            } else {
                line_out.push(chars[i]);
                i += 1;
            }
        }
        out.push_str(&line_out);
        out.push('\n');
    }
    out
}

#[derive(Debug, Default)]
struct Behaviour {
    edge_ports: BTreeMap<String, usize>,
    /// port -> internal signal it aliases (`out1 <= internal`).
    aliases: BTreeMap<String, String>,
    reset_low: BTreeSet<String>,
    reset_high: BTreeSet<String>,
    literals: BTreeMap<String, Vec<String>>,
    toggles: BTreeMap<String, Vec<i64>>,
}

fn analyse_behaviour(files: &[(String, String)]) -> Behaviour {
    let mut b = Behaviour::default();
    for (name, content) in files {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".v") || lower.ends_with(".sv") {
            analyse_verilog_text(content, &mut b);
        } else {
            analyse_vhdl_ast(content, &mut b);
        }
    }
    b
}

fn ast_name(name: &Name) -> Option<String> {
    match name {
        Name::Designator(d) => match &d.item {
            vhdl_lang::ast::Designator::Identifier(sym) => Some(sym.name_utf8()),
            vhdl_lang::ast::Designator::Character(ch) => Some(char::from(*ch).to_string()),
            _ => None,
        },
        Name::Selected(_, suffix) => match &suffix.item.item {
            vhdl_lang::ast::Designator::Identifier(sym) => Some(sym.name_utf8()),
            _ => None,
        },
        Name::Slice(prefix, _) => ast_name(&prefix.item),
        Name::SelectedAll(prefix) => ast_name(&prefix.item),
        Name::CallOrIndexed(call) => ast_name(&call.name.item),
        _ => None,
    }
}

fn bitstring_to_binary(bs: &vhdl_lang::ast::BitString) -> String {
    let digits = bs.value.to_string();
    let radix = match bs.base {
        vhdl_lang::ast::BaseSpecifier::B
        | vhdl_lang::ast::BaseSpecifier::UB
        | vhdl_lang::ast::BaseSpecifier::SB => 2,
        vhdl_lang::ast::BaseSpecifier::O
        | vhdl_lang::ast::BaseSpecifier::UO
        | vhdl_lang::ast::BaseSpecifier::SO => 8,
        _ => 16,
    };
    let mut out = String::new();
    for ch in digits.chars() {
        if let Some(value) = ch.to_digit(radix) {
            match radix {
                2 => out.push_str(&format!("{value:b}")),
                8 => out.push_str(&format!("{value:03b}")),
                _ => out.push_str(&format!("{value:04b}")),
            }
        }
    }
    out
}

fn inc_edge(b: &mut Behaviour, name: &str) {
    *b.edge_ports.entry(name.to_ascii_lowercase()).or_default() += 1;
}

/// Walk an expression collecting clock edges and binary literals.
fn walk_expr(
    expr: &Expression,
    b: &mut Behaviour,
    consts: &BTreeMap<String, Vec<String>>,
    literals: &mut Vec<String>,
) {
    match expr {
        Expression::Binary(_, left, right) => {
            walk_expr(&left.item, b, consts, literals);
            walk_expr(&right.item, b, consts, literals);
        }
        Expression::Unary(_, inner) => walk_expr(&inner.item, b, consts, literals),
        Expression::Parenthesized(inner) => {
            if let ConditionalExpression::Simple(e) = &inner.item {
                walk_expr(e, b, consts, literals);
            }
        }
        Expression::Qualified(q) => walk_expr(&q.expr.item, b, consts, literals),
        Expression::Aggregate(elements) => {
            for element in elements {
                match &element.item {
                    ElementAssociation::Positional(value) => walk_expr(&value.item, b, consts, literals),
                    ElementAssociation::Named(_, value) => walk_expr(&value.item, b, consts, literals),
                }
            }
        }
        Expression::Name(name) => match name.as_ref() {
            Name::Attribute(attr) => {
                if let vhdl_lang::ast::AttributeDesignator::Ident(sym) = &attr.attr.item {
                    if sym.item.name_utf8().eq_ignore_ascii_case("event") {
                        if let Some(base) = ast_name(&attr.name.item) {
                            inc_edge(b, &base);
                        }
                    }
                }
            }
            Name::CallOrIndexed(call) => {
                if let Some(fname) = ast_name(&call.name.item) {
                    if fname.eq_ignore_ascii_case("rising_edge") || fname.eq_ignore_ascii_case("falling_edge") {
                        if let Some(arg) = call.parameters.items.first() {
                            if let vhdl_lang::ast::ActualPart::Expression(
                                vhdl_lang::ast::ConditionalExpression::Simple(e),
                            ) = &arg.actual.item
                            {
                                if let Some(base) = expr_name(e) {
                                    inc_edge(b, &base);
                                }
                            }
                        }
                    }
                }
                if let Some(base) = ast_name(&call.name.item) {
                    if let Some(values) = consts.get(&base.to_ascii_lowercase()) {
                        literals.extend(values.iter().cloned());
                    }
                }
                for arg in &call.parameters.items {
                    if let vhdl_lang::ast::ActualPart::Expression(ConditionalExpression::Simple(e)) =
                        &arg.actual.item
                    {
                        walk_expr(e, b, consts, literals);
                    }
                }
            }
            other => {
                if let Some(base) = ast_name(other) {
                    if let Some(values) = consts.get(&base.to_ascii_lowercase()) {
                        literals.extend(values.iter().cloned());
                    }
                }
            }
        },
        Expression::Literal(lit) => match lit {
            Literal::String(s) => literals.push(s.to_string()),
            Literal::BitString(bs) => literals.push(bitstring_to_binary(bs)),
            _ => {}
        },
        _ => {}
    }
}

/// `internal` or `not internal` (a simple alias source).
fn alias_source(expr: &Expression) -> Option<String> {
    match expr {
        Expression::Name(name) => match name.as_ref() {
            Name::Attribute(_) | Name::CallOrIndexed(_) => None,
            other => ast_name(other),
        },
        Expression::Unary(op, inner) if matches!(op.item.item, Operator::Not) => alias_source(&inner.item),
        Expression::Parenthesized(inner) => match &inner.item {
            ConditionalExpression::Simple(e) => alias_source(e),
            _ => None,
        },
        _ => None,
    }
}

fn expr_name(expr: &Expression) -> Option<String> {
    match expr {
        Expression::Name(name) => ast_name(name),
        Expression::Parenthesized(inner) => match &inner.item {
            ConditionalExpression::Simple(e) => expr_name(e),
            _ => None,
        },
        _ => None,
    }
}

/// `if reset = '0'` / `if not rst` / `if rst then` → (port, level).
fn reset_condition(expr: &Expression) -> Option<(String, char)> {
    match expr {
        Expression::Binary(op, left, right) if matches!(op.item.item, Operator::EQ) => {
            let level = match &right.item {
                Expression::Literal(Literal::Character(ch)) => Some(*ch as char),
                _ => match &left.item {
                    Expression::Literal(Literal::Character(ch)) => Some(*ch as char),
                    _ => None,
                },
            }?;
            if level != '0' && level != '1' {
                return None;
            }
            expr_name(&left.item).or_else(|| expr_name(&right.item)).map(|n| (n, level))
        }
        Expression::Unary(op, inner) if matches!(op.item.item, Operator::Not) => {
            expr_name(&inner.item).map(|n| (n, '0'))
        }
        other => expr_name(other).map(|n| (n, '1')),
    }
}

fn expr_is_zero(expr: &Expression) -> bool {
    match expr {
        Expression::Literal(Literal::String(s)) => !s.to_string().is_empty() && s.to_string().chars().all(|c| c == '0'),
        Expression::Literal(Literal::BitString(bs)) => bs.value.to_string().chars().all(|c| c == '0' || c == 'O' || c == 'o'),
        Expression::Literal(Literal::AbstractLiteral(vhdl_lang::ast::AbstractLiteral::Integer(v))) => *v == 0,
        Expression::Aggregate(elements) => elements.iter().any(|element| match &element.item {
            ElementAssociation::Named(choices, value) => {
                choices.iter().any(|c| matches!(c.item, Choice::Others))
                    && matches!(&value.item, Expression::Literal(Literal::Character(ch)) if *ch == b'0')
            }
            ElementAssociation::Positional(value) => expr_is_zero(&value.item),
        }),
        Expression::Parenthesized(inner) => match &inner.item {
            ConditionalExpression::Simple(e) => expr_is_zero(e),
            _ => false,
        },
        _ => false,
    }
}

fn branch_clears(statements: &[vhdl_lang::ast::LabeledSequentialStatement]) -> bool {
    for stmt in statements {
        match &stmt.statement.item {
            SequentialStatement::SignalAssignment(sa) => {
                let mut clears = false;
                for_each_waveform(&sa.rhs, &mut |expr| {
                    if expr_is_zero(expr) {
                        clears = true;
                    }
                });
                if clears {
                    return true;
                }
            }
            SequentialStatement::If(ifstmt) => {
                for cond in &ifstmt.conds.conditionals {
                    if branch_clears(&cond.item) {
                        return true;
                    }
                }
                if let Some((body, _)) = &ifstmt.conds.else_item {
                    if branch_clears(body) {
                        return true;
                    }
                }
            }
            SequentialStatement::Case(case) => {
                for alt in &case.alternatives {
                    if branch_clears(&alt.item) {
                        return true;
                    }
                }
            }
            SequentialStatement::Loop(lp) if branch_clears(&lp.statements) => return true,
            _ => {}
        }
    }
    false
}

fn for_each_waveform(rhs: &AssignmentRightHand<Waveform>, f: &mut impl FnMut(&Expression)) {
    match rhs {
        AssignmentRightHand::Simple(Waveform::Elements(elements)) => {
            for element in elements {
                f(&element.value.item);
            }
        }
        AssignmentRightHand::Simple(Waveform::Unaffected(_)) => {}
        AssignmentRightHand::Conditional(conds) => {
            for cond in &conds.conditionals {
                for_each_waveform(&AssignmentRightHand::Simple(cond.item.clone()), f);
            }
            if let Some((item, _)) = &conds.else_item {
                for_each_waveform(&AssignmentRightHand::Simple(item.clone()), f);
            }
        }
        AssignmentRightHand::Selected(selection) => {
            for alt in &selection.alternatives {
                for_each_waveform(&AssignmentRightHand::Simple(alt.item.clone()), f);
            }
        }
    }
}

fn collect_ints_seq(statements: &[vhdl_lang::ast::LabeledSequentialStatement], out: &mut Vec<i64>) {
    for stmt in statements {
        match &stmt.statement.item {
            SequentialStatement::If(ifstmt) => {
                for cond in &ifstmt.conds.conditionals {
                    collect_ints_expr(&cond.condition.item, out);
                    collect_ints_seq(&cond.item, out);
                }
                if let Some((body, _)) = &ifstmt.conds.else_item {
                    collect_ints_seq(body, out);
                }
            }
            SequentialStatement::Case(case) => {
                collect_ints_expr(&case.expression.item, out);
                for alt in &case.alternatives {
                    collect_ints_seq(&alt.item, out);
                }
            }
            SequentialStatement::Loop(lp) => collect_ints_seq(&lp.statements, out),
            SequentialStatement::SignalAssignment(sa) => {
                for_each_waveform(&sa.rhs, &mut |expr| collect_ints_expr(expr, out));
            }
            _ => {}
        }
    }
}

fn collect_ints_expr(expr: &Expression, out: &mut Vec<i64>) {
    match expr {
        Expression::Literal(Literal::AbstractLiteral(vhdl_lang::ast::AbstractLiteral::Integer(v))) => {
            if *v >= 2 {
                out.push(*v as i64);
            }
        }
        Expression::Binary(_, l, r) => {
            collect_ints_expr(&l.item, out);
            collect_ints_expr(&r.item, out);
        }
        Expression::Unary(_, inner) => collect_ints_expr(&inner.item, out),
        Expression::Parenthesized(inner) => {
            if let ConditionalExpression::Simple(e) = &inner.item {
                collect_ints_expr(e, out);
            }
        }
        _ => {}
    }
}

fn record_assignment(
    target: &Target,
    rhs: &AssignmentRightHand<Waveform>,
    b: &mut Behaviour,
    consts: &BTreeMap<String, Vec<String>>,
    ints: &[i64],
) {
    let name = match target {
        Target::Name(n) => ast_name(n),
        Target::Aggregate(_) => None,
    };
    let Some(name) = name else { return };
    let lower = name.to_ascii_lowercase();
    for_each_waveform(rhs, &mut |expr| {
        let mut literals = Vec::new();
        walk_expr(expr, b, consts, &mut literals);
        if !literals.is_empty() {
            b.literals.entry(lower.clone()).or_default().extend(literals);
        }
        if let Some(internal) = alias_source(expr) {
            if !internal.eq_ignore_ascii_case(&name) {
                b.aliases.insert(lower.clone(), internal.to_ascii_lowercase());
            }
        }
        if let Expression::Unary(op, inner) = expr {
            if matches!(op.item.item, Operator::Not) && expr_name(&inner.item).map(|n| n.eq_ignore_ascii_case(&name)).unwrap_or(false) {
                b.toggles.entry(lower.clone()).or_default().extend_from_slice(ints);
            }
        }
    });
}

fn walk_seq(
    statements: &[vhdl_lang::ast::LabeledSequentialStatement],
    b: &mut Behaviour,
    consts: &BTreeMap<String, Vec<String>>,
    ints: &[i64],
) {
    for stmt in statements {
        match &stmt.statement.item {
            SequentialStatement::SignalAssignment(sa) => {
                record_assignment(&sa.target.item, &sa.rhs, b, consts, ints);
            }
            SequentialStatement::If(ifstmt) => {
                for cond in &ifstmt.conds.conditionals {
                    let mut lits = Vec::new();
                    walk_expr(&cond.condition.item, b, consts, &mut lits);
                    if let Some((name, level)) = reset_condition(&cond.condition.item) {
                        if branch_clears(&cond.item) {
                            if level == '0' {
                                b.reset_low.insert(name.to_ascii_lowercase());
                            } else {
                                b.reset_high.insert(name.to_ascii_lowercase());
                            }
                        }
                    }
                    walk_seq(&cond.item, b, consts, ints);
                }
                if let Some((body, _)) = &ifstmt.conds.else_item {
                    walk_seq(body, b, consts, ints);
                }
            }
            SequentialStatement::Case(case) => {
                let mut lits = Vec::new();
                walk_expr(&case.expression.item, b, consts, &mut lits);
                for alt in &case.alternatives {
                    walk_seq(&alt.item, b, consts, ints);
                }
            }
            SequentialStatement::Loop(lp) => walk_seq(&lp.statements, b, consts, ints),
            _ => {}
        }
    }
}

fn walk_concurrent(
    statements: &[vhdl_lang::ast::LabeledConcurrentStatement],
    b: &mut Behaviour,
    consts: &BTreeMap<String, Vec<String>>,
) {
    for stmt in statements {
        match &stmt.statement.item {
            ConcurrentStatement::Process(process) => {
                let mut ints = Vec::new();
                collect_ints_seq(&process.statements, &mut ints);
                walk_seq(&process.statements, b, consts, &ints);
            }
            ConcurrentStatement::Assignment(assign) => {
                record_assignment(&assign.assignment.target.item, &assign.assignment.rhs, b, consts, &[]);
            }
            ConcurrentStatement::Block(block) => walk_concurrent(&block.statements, b, consts),
            ConcurrentStatement::ForGenerate(gen) => walk_concurrent(&gen.body.statements, b, consts),
            ConcurrentStatement::IfGenerate(gen) => {
                for alt in &gen.conds.conditionals {
                    walk_concurrent(&alt.item.statements, b, consts);
                }
                if let Some((body, _)) = &gen.conds.else_item {
                    walk_concurrent(&body.statements, b, consts);
                }
            }
            ConcurrentStatement::CaseGenerate(gen) => {
                for alt in &gen.sels.alternatives {
                    walk_concurrent(&alt.item.statements, b, consts);
                }
            }
            _ => {}
        }
    }
}

fn collect_constants<'a>(
    decls: impl IntoIterator<Item = &'a Declaration>,
    consts: &mut BTreeMap<String, Vec<String>>,
) {
    for item in decls {
        if let Declaration::Object(obj) = item {
            if obj.class != vhdl_lang::ast::ObjectClass::Constant {
                continue;
            }
            let Some(expr) = &obj.expression else { continue };
            let ConditionalExpression::Simple(expr) = &expr.item else { continue };
            let mut values = Vec::new();
            let mut scratch = Behaviour::default();
            walk_expr(expr, &mut scratch, consts, &mut values);
            for ident in &obj.idents {
                consts.insert(ident.tree.item.name_utf8().to_ascii_lowercase(), values.clone());
            }
        }
    }
}

/// AST traversal for VHDL sources: processes, assignments, if/case bodies,
/// clock edges, reset clears, literals and ROM constants.
fn analyse_vhdl_ast(content: &str, b: &mut Behaviour) {
    let (design_file, _) = crate::elaboration::parse_source("pin.vhd", content);
    let mut consts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (_, unit) in &design_file.design_units {
        match unit {
            AnyDesignUnit::Primary(AnyPrimaryUnit::Entity(entity)) => {
                collect_constants(entity.decl.iter().map(|i| &i.item), &mut consts);
            }
            AnyDesignUnit::Secondary(AnySecondaryUnit::Architecture(arch)) => {
                collect_constants(arch.decl.iter().map(|i| &i.item), &mut consts);
            }
            _ => {}
        }
    }
    for (_, unit) in &design_file.design_units {
        if let AnyDesignUnit::Secondary(AnySecondaryUnit::Architecture(arch)) = unit {
            walk_concurrent(&arch.statements, b, &consts);
        }
    }
    // Propagate behaviour through simple concurrent aliases so a buzzer or
    // 7-seg driver on an internal signal is still detected on `out1`.
    let aliases = b.aliases.clone();
    for (port, internal) in aliases {
        if let Some(literals) = b.literals.get(&internal).cloned() {
            b.literals.entry(port.clone()).or_default().extend(literals);
        }
        if let Some(toggles) = b.toggles.get(&internal).cloned() {
            b.toggles.entry(port).or_default().extend(toggles);
        }
    }
}

/// Lightweight fallback for Verilog sources (the Rust front-end extracts
/// modules; behavioural hints still come from the text).
fn analyse_verilog_text(content: &str, b: &mut Behaviour) {
    let text = strip_comments(content).to_ascii_lowercase();
    let edge_re = Regex::new(r"posedge\s+([a-z_]\w*)|negedge\s+([a-z_]\w*)").unwrap();
    for cap in edge_re.captures_iter(&text) {
        if let Some(name) = cap.iter().skip(1).flatten().next() {
            inc_edge(b, name.as_str());
        }
    }
    let reset_re = Regex::new(r"if\s*\(\s*(!|~)?\s*([a-z_]\w*)\s*(==\s*1'b([01]))?\s*\)").unwrap();
    for cap in reset_re.captures_iter(&text) {
        let name = cap[2].to_owned();
        let level = if cap[1].is_empty() && cap[3].is_empty() {
            '1'
        } else if !cap[1].is_empty() {
            '0'
        } else {
            cap[4].chars().next().unwrap_or('1')
        };
        let start = cap.get(0).map(|m| m.end()).unwrap_or(0);
        let window = &text[start..(start + 500).min(text.len())];
        if window.contains("<=") {
            if level == '0' {
                b.reset_low.insert(name);
            } else {
                b.reset_high.insert(name);
            }
        }
    }
    let assign_re = Regex::new(r"([a-z_]\w*)\s*(?:\[[^\]]*\])?\s*<=\s*([^;]+);").unwrap();
    let vlit_re = Regex::new(r#"\d*'[bB]([01_]+)"#).unwrap();
    let int_re = Regex::new(r"\b(\d{2,})\b").unwrap();
    for cap in assign_re.captures_iter(&text) {
        let target = cap[1].to_owned();
        for lit in vlit_re.captures_iter(&cap[2]) {
            b.literals.entry(target.clone()).or_default().push(lit[1].replace('_', ""));
        }
        if cap[2].replace(' ', "") == format!("~{}", target) {
            let start = cap.get(0).map(|m| m.end()).unwrap_or(0);
            let window = &text[start.saturating_sub(400)..(start + 200).min(text.len())];
            let ints: Vec<i64> = int_re.captures_iter(window)
                .filter_map(|c| c[1].parse().ok()).collect();
            b.toggles.entry(target).or_default().extend(ints);
        }
    }
}

fn port_role(port: &crate::elaboration::ElaboratedPort, b: &Behaviour, board: &BoardProfile) -> (String, String, String) {
    let name = port.name.to_ascii_lowercase();
    let is_input = port.direction == PortDirection::In;
    let width = port.width.unwrap_or(1).max(1) as usize;

    if is_input && b.edge_ports.contains_key(&name) {
        return ("clock".into(), "high".into(), format!("used as a clock edge in the HDL ({})", port.name));
    }
    if is_input {
        if b.reset_low.contains(&name) {
            return ("reset".into(), "high".into(), "clears registers when '0' (active-low reset)".into());
        }
        if b.reset_high.contains(&name) {
            return ("reset".into(), "medium".into(), "clears registers when '1' (active-high reset)".into());
        }
        if name.contains("reset") || name.contains("rst") {
            return ("reset".into(), "medium".into(), "named like a reset".into());
        }
    }
    if !is_input {
        let lits = b.literals.get(&name).cloned().unwrap_or_default();
        let distinct: BTreeSet<&String> = lits.iter().collect();
        if matches!(width, 7 | 8) && distinct.len() >= 3 {
            return ("segment".into(), "high".into(), format!("{width}-bit output assigned {} distinct segment patterns", distinct.len()));
        }
        if (2..=4).contains(&width) {
            let one_hot = distinct
                .iter()
                .filter(|l| l.chars().filter(|c| *c == '0').count() == 1 || l.chars().filter(|c| *c == '1').count() == 1)
                .count();
            if one_hot >= 2 {
                return ("digit".into(), "high".into(), format!("{width}-bit one-hot digit-select codes"));
            }
        }
        // A named protocol line wins over an accidental audio-rate toggle
        // (a UART TX bit toggles fast too).
        let peripheral_hint = ["uart", "txd", "rxd", "vga", "lcd", "scl", "sda", "ps2"]
            .iter()
            .any(|hint| name.contains(hint));
        if width == 1 && !peripheral_hint {
            if let Some(limits) = b.toggles.get(&name) {
                let clock_hz = board.clock_hz().unwrap_or(0.0);
                if clock_hz > 0.0
                    && limits.iter().any(|n| {
                        let f = clock_hz / (2.0 * (*n as f64 + 1.0));
                        (20.0..=20_000.0).contains(&f)
                    })
                {
                    return ("buzzer".into(), "high".into(), "toggled by a counter at an audible frequency".into());
                }
                if !limits.is_empty() {
                    return ("led".into(), "high".into(), "toggled by a slow counter (visible blink)".into());
                }
            }
        }
        if name.contains("seg") || name.contains("seven") || name.contains("hex") || name.contains("display") {
            return ("segment".into(), "medium".into(), "named like a 7-segment bus".into());
        }
        if name.contains("dig") || name.contains("tube") {
            return ("digit".into(), "medium".into(), "named like a digit select".into());
        }
    }
    let named = if name.contains("led") {
        Some(("led", "named like an LED"))
    } else if name.contains("buzz") || name.contains("beep") || name.contains("spk") {
        Some(("buzzer", "named like a buzzer"))
    } else if name.contains("uart") || name.contains("txd") {
        Some(("uart_tx", "named like a UART transmit line"))
    } else if name.contains("rxd") {
        Some(("uart_rx", "named like a UART receive line"))
    } else if name.contains("lcd") {
        Some(("lcd", "named like an LCD signal"))
    } else if name.contains("vga") || name.contains("hsync") || name.contains("vsync") {
        Some(("vga", "named like a VGA signal"))
    } else if name.contains("scl") || name.contains("sda") {
        Some(("i2c", "named like an I2C line"))
    } else if name.contains("ps2") || name.contains("ps_") {
        Some(("ps2", "named like a PS/2 line"))
    } else if name.contains("ir") || name.contains("nec") {
        Some(("ir", "named like an IR signal"))
    } else {
        None
    };
    if let Some((role, why)) = named {
        return (role.to_owned(), "medium".into(), why.to_owned());
    }
    if is_input {
        ("button".into(), "low".into(), "input read by the logic - wired to a KEY (check this)".into())
    } else {
        ("led".into(), "low".into(), "plain logic output - shown on an LED (check this)".into())
    }
}

/// Infer roles and pins for every top-level port.
pub fn auto_assign(files: &[(String, String)], board: &BoardProfile, options: &PinAssignOptions) -> PinAssignResult {
    let hdl: Vec<(String, String)> = files
        .iter()
        .filter(|(name, _)| {
            let n = name.to_ascii_lowercase();
            n.ends_with(".vhd") || n.ends_with(".vhdl") || n.ends_with(".v") || n.ends_with(".sv")
        })
        .cloned()
        .collect();
    if hdl.is_empty() {
        return PinAssignResult { warnings: vec!["No HDL sources found".into()], ..Default::default() };
    }
    let has_verilog = hdl.iter().any(|(n, _)| {
        let n = n.to_ascii_lowercase();
        n.ends_with(".v") || n.ends_with(".sv")
    });
    let entity: Option<ElaboratedEntity> = if has_verilog {
        let extraction = extract_verilog(&hdl);
        let module = options
            .top
            .as_ref()
            .and_then(|t| extraction.modules.iter().find(|m| m.name.eq_ignore_ascii_case(t)))
            .or_else(|| extraction.modules.first());
        module.map(crate::sim_batch::verilog_entity)
    } else {
        let elaborated = elaborate(
            &hdl,
            &ElaborationOptions { top: options.top.clone(), board: Some(board.clone()), ..Default::default() },
        );
        elaborated
            .top
            .as_ref()
            .and_then(|t| elaborated.entities.iter().find(|e| &e.name == t))
            .or_else(|| elaborated.entities.first())
            .cloned()
    };
    let Some(entity) = entity else {
        return PinAssignResult { warnings: vec!["No entity/module with ports found in the sources.".into()], ..Default::default() };
    };
    let behaviour = analyse_behaviour(&hdl);

    let mut result = PinAssignResult { ok: true, top: Some(entity.name.clone()), ..Default::default() };
    let mut used: BTreeSet<String> = options.existing.values().map(|p| p.to_ascii_uppercase()).collect();

    for port in &entity.ports {
        let width = port.width.unwrap_or(1).max(1) as usize;
        let (role, confidence, reason) = port_role(port, &behaviour, board);
        let mut pool = pins_for_role(&role, board);
        pool.retain(|p| !p.is_empty());
        let mut pins = Vec::new();
        for bit in 0..width {
            // Real VHDL element index: LED(4 downto 1) -> LED[1]..LED[4].
            let index = match (port.right, port.downto) {
                (Some(right), true) => right + bit as i64,
                (Some(right), false) => right - bit as i64,
                _ => bit as i64,
            };
            let node = if width == 1 { port.name.clone() } else { format!("{}[{}]", port.name, index) };
            if let Some(existing) = options
                .existing
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&node))
                .map(|(_, v)| v.clone())
            {
                pins.push(PinAssignment { node, pin: existing.to_ascii_uppercase(), label: "kept (already assigned)".into() });
                continue;
            }
            let pin = pool.iter().find(|p| !used.contains(&p.to_ascii_uppercase())).cloned();
            match pin {
                Some(pin) => {
                    used.insert(pin.to_ascii_uppercase());
                    let label = pin_label(&role, board);
                    pins.push(PinAssignment { node, pin, label });
                }
                None => {
                    result.unassigned.push(json!({"node": node, "port": port.name, "role": role,
                        "reason": format!("no free board pin left for role '{role}'")}));
                }
            }
        }
        for assignment in &pins {
            result.assignments.insert(assignment.node.clone(), assignment.pin.clone());
        }
        if confidence != "high" && !pins.is_empty() {
            result.needs_review.push(port.name.clone());
        }
        result.ports.push(PortDecision {
            port: port.name.clone(),
            direction: match port.direction {
                PortDirection::In => "in",
                PortDirection::Out => "out",
                PortDirection::InOut => "inout",
                PortDirection::Buffer => "buffer",
                PortDirection::Linkage => "linkage",
            }
            .into(),
            width,
            role,
            confidence,
            reason,
            pins,
        });
    }
    if !result.unassigned.is_empty() {
        result.warnings.push(format!(
            "{} node(s) could not be placed - the board has no free pin for them.",
            result.unassigned.len()
        ));
    }
    result
}

fn pin_label(role: &str, board: &BoardProfile) -> String {
    match role {
        "clock" => board.board.clock_port.clone().unwrap_or_else(|| "clock".into()),
        "reset" => board.board.reset_port.clone().unwrap_or_else(|| "reset".into()),
        "led" => "LED".into(),
        "button" => "KEY".into(),
        "segment" => "SEG".into(),
        "digit" => "DIG".into(),
        "buzzer" => board.board.buzzer.as_ref().and_then(|b| b.port.clone()).unwrap_or_else(|| "buzzer".into()),
        other => other.to_ascii_uppercase(),
    }
}

/// Flat board pin table (role, label, pin) for the active profile.
pub fn board_pin_table(board: &BoardProfile) -> Vec<Value> {
    let mut rows = Vec::new();
    let roles = [
        "clock", "reset", "led", "button", "switch", "segment", "digit", "buzzer",
        "uart_tx", "uart_rx", "lcd", "vga", "i2c", "ps2", "ir", "sdram",
    ];
    for role in roles {
        for (idx, pin) in pins_for_role(role, board).into_iter().enumerate() {
            if pin.is_empty() {
                continue;
            }
            rows.push(json!({"role": role, "label": format!("{role}{}", idx + 1), "pin": pin}));
        }
    }
    rows
}

/// Merge assignments into the project's `.qsf` (safe by default).
pub fn apply_to_qsf(
    project_dir: &Path,
    board: &BoardProfile,
    top: &str,
    assignments: &BTreeMap<String, String>,
    only_missing: bool,
) -> io::Result<PathBuf> {
    let qsf = choose_qsf(project_dir, top);
    let original = std::fs::read_to_string(&qsf).unwrap_or_default();
    let merged = merge_assignments(&original, board, top, assignments, only_missing);
    std::fs::write(&qsf, merged)?;
    Ok(qsf)
}

/// Every explicit location assignment across the folder's `.qsf` files.
/// Later files win, matching Quartus' single-project semantics.
pub fn read_all_qsf_assignments(dir: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut qsfs: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().map(|x| x.eq_ignore_ascii_case("qsf")).unwrap_or(false))
                .collect()
        })
        .unwrap_or_default();
    qsfs.sort();
    for qsf in qsfs {
        if let Ok(text) = std::fs::read_to_string(qsf) {
            // The real QSF parser ignores commented-out lines and handles
            // braced/quoted targets.
            let doc = crate::qsf::parse_qsf_text(&text);
            for assignment in doc.locations {
                out.insert(assignment.target, assignment.pin.to_ascii_uppercase());
            }
        }
    }
    out
}

fn choose_qsf(dir: &Path, top: &str) -> PathBuf {
    let mut qsfs: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().map(|x| x.eq_ignore_ascii_case("qsf")).unwrap_or(false))
                .collect()
        })
        .unwrap_or_default();
    qsfs.sort();
    for q in &qsfs {
        if let Ok(text) = std::fs::read_to_string(q) {
            let doc = crate::qsf::parse_qsf_text(&text);
            if let Some(found) = doc.top() {
                if found.eq_ignore_ascii_case(top) {
                    return q.clone();
                }
            }
        }
    }
    let named = dir.join(format!("{top}.qsf"));
    if named.exists() || qsfs.is_empty() {
        return named;
    }
    if qsfs.len() == 1 {
        return qsfs.remove(0);
    }
    named
}

/// Convenience for callers that need the IO standard of the active profile.
pub fn io_standard(board: &BoardProfile) -> Option<String> {
    board.device().and_then(|d| d.io_standard.clone())
}

/// Convenience: flat pins of a bus key from the active profile.
pub fn profile_bus(board: &BoardProfile, key: &str) -> Vec<String> {
    let exact = board.pins_for(key);
    if exact.is_empty() {
        board.bus_pins(key)
    } else {
        exact
    }
}

/// Value shape used by the server for `/api/pins/table`.
pub fn pin_table_value(board: &BoardProfile) -> Value {
    json!({"board": board.board.name, "pins": board_pin_table(board)})
}

/// Keep the typed PinEntry API exercised (profile pin maps may be scalar).
pub fn pin_entry_pins(entry: &PinEntry) -> Vec<String> {
    entry.pins()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::BoardRegistry;
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn registry() -> BoardRegistry {
        BoardRegistry::load(&repo_root()).unwrap()
    }

    fn board() -> BoardProfile {
        registry().default_board().unwrap().clone()
    }

    #[test]
    fn clock_vs_divided_clock() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity clkdiv is port(osc: in std_logic; slow: out std_logic; q: out std_logic); end;
architecture rtl of clkdiv is signal c: integer := 0; signal s: std_logic := '0';
begin
  process(osc) begin if rising_edge(osc) then
    if c = 24_999 then c <= 0; s <= not s; else c <= c + 1; end if;
  end if; end process;
  slow <= s; q <= s;
end;
"#;
        let res = auto_assign(&[("clkdiv.vhd".into(), src.into())], &board(), &PinAssignOptions::safe());
        let port = res.ports.iter().find(|p| p.port == "osc").unwrap();
        assert_eq!(port.role, "clock");
        assert_eq!(port.confidence, "high");
    }

    #[test]
    fn active_low_and_active_high_resets() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity rsts is port(clk: in std_logic; rst_n: in std_logic; rst: in std_logic; q: out std_logic_vector(3 downto 0)); end;
architecture rtl of rsts is signal c: std_logic_vector(3 downto 0) := "0000";
begin
  process(clk, rst_n, rst) begin
    if rst_n = '0' then c <= "0000";
    elsif rst = '1' then c <= "0000";
    elsif rising_edge(clk) then c <= c + 1; end if;
  end process;
  q <= c;
end;
"#;
        let res = auto_assign(&[("rsts.vhd".into(), src.into())], &board(), &PinAssignOptions::safe());
        assert_eq!(res.ports.iter().find(|p| p.port == "rst_n").unwrap().role, "reset");
        assert_eq!(res.ports.iter().find(|p| p.port == "rst").unwrap().role, "reset");
    }

    #[test]
    fn seven_segment_and_digit_mux() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity muxdisp is port(clk: in std_logic; seg: out std_logic_vector(6 downto 0); dig: out std_logic_vector(3 downto 0)); end;
architecture rtl of muxdisp is signal ph: integer := 0;
begin
  process(clk) begin if rising_edge(clk) then ph <= ph + 1; end if; end process;
  process(ph) begin
    case ph mod 4 is
      when 0 => dig <= "1110"; seg <= "1000000";
      when 1 => dig <= "1101"; seg <= "1111001";
      when 2 => dig <= "1011"; seg <= "0100100";
      when others => dig <= "0111"; seg <= "0110000";
    end case;
  end process;
end;
"#;
        let res = auto_assign(&[("muxdisp.vhd".into(), src.into())], &board(), &PinAssignOptions::safe());
        assert_eq!(res.ports.iter().find(|p| p.port == "seg").unwrap().role, "segment");
        assert_eq!(res.ports.iter().find(|p| p.port == "dig").unwrap().role, "digit");
        assert_eq!(res.ports.iter().find(|p| p.port == "seg").unwrap().pins.len(), 7);
    }

    #[test]
    fn audio_buzzer_and_uart() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity sound is port(clk: in std_logic; beep: out std_logic; txd: out std_logic); end;
architecture rtl of sound is signal c: integer := 0; signal b: std_logic := '0';
begin
  process(clk) begin if rising_edge(clk) then
    if c = 31249 then c <= 0; b <= not b; else c <= c + 1; end if;
  end if; end process;
  beep <= b;
  txd <= b;
end;
"#;
        let res = auto_assign(&[("sound.vhd".into(), src.into())], &board(), &PinAssignOptions::safe());
        assert_eq!(res.ports.iter().find(|p| p.port == "beep").unwrap().role, "buzzer");
        assert_eq!(res.ports.iter().find(|p| p.port == "txd").unwrap().role, "uart_tx");
    }

    #[test]
    fn rom_constant_array_is_read_from_the_ast() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity rom7 is port(clk: in std_logic; seg: out std_logic_vector(6 downto 0)); end;
architecture rtl of rom7 is
  type rom_t is array (0 to 3) of std_logic_vector(6 downto 0);
  constant ROM : rom_t := ("1000000", "1111001", "0100100", "0110000");
  signal idx : integer range 0 to 3 := 0;
begin
  process(clk) begin if rising_edge(clk) then idx <= (idx + 1) mod 4; end if; end process;
  seg <= ROM(idx);
end;
"#;
        let res = auto_assign(&[("rom7.vhd".into(), src.into())], &board(), &PinAssignOptions::safe());
        assert_eq!(res.ports.iter().find(|p| p.port == "seg").unwrap().role, "segment");
    }

    #[test]
    fn qsf_vector_nodes_use_real_vhdl_indices() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity idxled is port(clk: in std_logic; LED: out std_logic_vector(4 downto 1)); end;
architecture rtl of idxled is signal c: std_logic_vector(4 downto 1) := "0000";
begin process(clk) begin if rising_edge(clk) then c <= c + 1; end if; end process; LED <= c; end;
"#;
        let res = auto_assign(&[("idxled.vhd".into(), src.into())], &board(), &PinAssignOptions::safe());
        let led = res.ports.iter().find(|p| p.port == "LED").unwrap();
        let nodes: Vec<&str> = led.pins.iter().map(|p| p.node.as_str()).collect();
        assert_eq!(nodes, vec!["LED[1]", "LED[2]", "LED[3]", "LED[4]"]);
    }

    #[test]
    fn existing_qsf_locks_are_excluded() {
        let dir = std::env::temp_dir().join(format!("cyclone_pins_existing_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let b = board();
        let led_pin = b.bus_pins("LED").first().cloned().unwrap_or_default();
        std::fs::write(
            dir.join("top.qsf"),
            format!("set_location_assignment {led_pin} -to LED[0]\n"),
        )
        .unwrap();
        let existing = read_all_qsf_assignments(&dir);
        assert!(existing.contains_key("LED[0]"));
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity excl is port(clk: in std_logic; LED: out std_logic_vector(3 downto 0)); end;
architecture rtl of excl is signal c: std_logic_vector(3 downto 0) := "0000";
begin process(clk) begin if rising_edge(clk) then c <= c + 1; end if; end process; LED <= c; end;
"#;
        let options = PinAssignOptions { only_missing: true, existing, ..Default::default() };
        let res = auto_assign(&[("excl.vhd".into(), src.into())], &b, &options);
        let nodes: Vec<&str> = res.ports.iter().flat_map(|p| p.pins.iter()).map(|p| p.node.as_str()).collect();
        assert!(nodes.contains(&"LED[0]"));
        let mut pins: Vec<&str> = res.assignments.values().map(String::as_str).collect();
        let unique: BTreeSet<&str> = pins.iter().copied().collect();
        assert_eq!(pins.len(), unique.len(), "duplicate physical pin: {pins:?}");
        pins.sort_unstable();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qsf_reader_ignores_comments_and_handles_braces() {
        let dir = std::env::temp_dir().join(format!("cyclone_pins_qsf_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(
            dir.join("top.qsf"),
            "# set_location_assignment PIN_9 -to fake\nset_location_assignment {PIN_23} -to \"LED[0]\"\n",
        )
        .unwrap();
        let map = read_all_qsf_assignments(&dir);
        assert!(!map.contains_key("fake"), "commented assignment parsed: {map:?}");
        assert_eq!(map.get("LED[0]").map(String::as_str), Some("PIN_23"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_alias_propagates_buzzer_detection() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity alias_buzz is port(clk: in std_logic; out1: out std_logic); end;
architecture rtl of alias_buzz is
  signal internal: std_logic := '0';
  signal c: integer := 0;
begin
  process(clk) begin if rising_edge(clk) then
    if c = 31249 then c <= 0; internal <= not internal; else c <= c + 1; end if;
  end if; end process;
  out1 <= internal;
end;
"#;
        let res = auto_assign(&[("alias_buzz.vhd".into(), src.into())], &board(), &PinAssignOptions::safe());
        assert_eq!(res.ports.iter().find(|p| p.port == "out1").unwrap().role, "buzzer");
    }

    #[test]
    fn fallback_leds_and_keys_are_flagged() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity plain is port(clk: in std_logic; a: in std_logic; y: out std_logic); end;
architecture rtl of plain is begin process(clk) begin if rising_edge(clk) then y <= a; end if; end process; end;
"#;
        let res = auto_assign(&[("plain.vhd".into(), src.into())], &board(), &PinAssignOptions::safe());
        let y = res.ports.iter().find(|p| p.port == "y").unwrap();
        assert_eq!(y.role, "led");
        assert_eq!(y.confidence, "low");
        assert!(res.needs_review.contains(&"y".to_owned()));
    }

    #[test]
    fn only_missing_preserves_manual_qsf_locks() {
        let board = board();
        let dir = std::env::temp_dir().join(format!("cyclone_pins_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let qsf = dir.join("top.qsf");
        std::fs::write(&qsf, "set_location_assignment PIN_1 -to led\n").unwrap();
        let mut assignments = BTreeMap::new();
        assignments.insert("LED".to_owned(), "PIN_2".to_owned());
        assignments.insert("clk".to_owned(), "PIN_3".to_owned());
        let path = apply_to_qsf(&dir, &board, "top", &assignments, true).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("PIN_1 -to led"));
        assert!(!text.contains("PIN_2 -to LED"));
        assert!(text.contains("PIN_3 -to clk"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_board_uses_second_profile_pins_and_device() {
        let registry = registry();
        let second = registry.boards().find(|b| b.id != registry.default_id()).unwrap().clone();
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity demo is port(clk: in std_logic; led: out std_logic_vector(1 downto 0)); end;
architecture rtl of demo is signal c: std_logic_vector(1 downto 0) := "00";
begin process(clk) begin if rising_edge(clk) then c <= c + 1; end if; end process; led <= c; end;
"#;
        let res = auto_assign(&[("demo.vhd".into(), src.into())], &second, &PinAssignOptions::safe());
        assert!(res.ok);
        let allowed: BTreeSet<String> = second
            .pin_map
            .values()
            .flat_map(|v| PinEntry::from_value(v).map(|p| p.pins()).unwrap_or_default())
            .collect();
        for pin in res.assignments.values() {
            assert!(allowed.contains(pin), "pin {pin} not in second board profile");
        }
        let dir = std::env::temp_dir().join(format!("cyclone_pins_multi_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = apply_to_qsf(&dir, &second, &res.top.clone().unwrap(), &res.assignments, true).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        if let Some(device) = second.device() {
            if let Some(part) = &device.quartus_device {
                assert!(text.contains(part), "{text}");
            }
            if let Some(std) = &device.io_standard {
                assert!(text.contains(std), "{text}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
