//! VHDL elaboration on top of `vhdl_lang`.
//!
//! This is the single Rust front-end for VHDL interface extraction. It parses
//! real VHDL-2008 with the `vhdl_lang` AST, evaluates generic/constant integer
//! expressions with VHDL semantics, resolves generic-dependent port ranges,
//! builds the instantiation graph and selects the top entity.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use vhdl_lang::ast::{
    AbstractLiteral, AnyDesignUnit, AnyPrimaryUnit, AnySecondaryUnit, ArchitectureBody,
    ConcurrentStatement, ConditionalExpression, Declaration, DesignFile, Direction, DiscreteRange,
    EntityDeclaration, Expression, InstantiatedUnit, InterfaceDeclaration, InterfaceList, Literal,
    Mode, ModeIndication, Name, ObjectClass, Operator, Range, SubtypeConstraint,
};
use vhdl_lang::{Source, VHDLParser, VHDLStandard};
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::board::BoardProfile;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalError {
    pub expression: String,
    pub message: String,
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot evaluate '{}': {}", self.expression, self.message)
    }
}

impl std::error::Error for EvalError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortDirection {
    In,
    Out,
    InOut,
    Buffer,
    Linkage,
}

impl From<Mode> for PortDirection {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::In => PortDirection::In,
            Mode::Out => PortDirection::Out,
            Mode::InOut => PortDirection::InOut,
            Mode::Buffer => PortDirection::Buffer,
            Mode::Linkage => PortDirection::Linkage,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElaboratedPort {
    pub name: String,
    pub direction: PortDirection,
    pub type_name: String,
    pub type_text: String,
    pub left: Option<i64>,
    pub right: Option<i64>,
    pub downto: bool,
    pub width: Option<i64>,
    /// True for array types (vector/`std_logic_vector`/`signed`/…); false for
    /// scalars, including `integer range 0 to 255` which still has width 1.
    pub is_vector: bool,
    /// True when a range was present in the source and every bound resolved.
    pub resolved: bool,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenericParam {
    pub name: String,
    pub type_name: String,
    pub default_expr: Option<String>,
    pub default_value: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElaboratedEntity {
    pub name: String,
    pub file: String,
    pub ports: Vec<ElaboratedPort>,
    pub generics: Vec<GenericParam>,
    /// Entities instantiated anywhere in this entity's architectures.
    pub instantiates: BTreeSet<String>,
}

impl ElaboratedEntity {
    pub fn port(&self, name: &str) -> Option<&ElaboratedPort> {
        self.ports.iter().find(|p| p.name.eq_ignore_ascii_case(name))
    }

    pub fn is_input(&self, name: &str) -> bool {
        self.port(name).map(|p| p.direction == PortDirection::In).unwrap_or(false)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ElaborationOptions {
    /// Caller-supplied generic overrides layered over entity defaults.
    pub generics: BTreeMap<String, i64>,
    pub top: Option<String>,
    pub board: Option<BoardProfile>,
}

/// One parser diagnostic with its real source position, so callers can build
/// `file:line:column` error payloads instead of a generic message.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ElaborationDiagnostic {
    pub file: String,
    pub line: u32,
    pub column: u32,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ElaborationResult {
    pub entities: Vec<ElaboratedEntity>,
    pub top: Option<String>,
    pub warnings: Vec<String>,
    pub diagnostics: Vec<String>,
    /// Structured form of `diagnostics` (same order).
    pub diagnostic_details: Vec<ElaborationDiagnostic>,
}

/// A generic environment: names are matched case-insensitively.
#[derive(Debug, Clone, Default)]
pub struct GenericEnv {
    values: BTreeMap<String, i64>,
}

impl GenericEnv {
    pub fn insert(&mut self, name: &str, value: i64) {
        self.values.insert(name.to_ascii_lowercase(), value);
    }

    pub fn get(&self, name: &str) -> Option<i64> {
        self.values.get(&name.to_ascii_lowercase()).copied()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &i64)> {
        self.values.iter()
    }
}

fn simple_name(name: &Name) -> Option<String> {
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
        Name::SelectedAll(prefix) => simple_name(&prefix.item),
        _ => None,
    }
}

fn type_name_of(name: &Name) -> String {
    simple_name(name).unwrap_or_else(|| name.to_string())
}

/// Evaluate one VHDL integer expression against an environment.
pub fn eval_expression(expr: &Expression, env: &GenericEnv) -> Result<i64, EvalError> {
    match expr {
        Expression::Literal(Literal::AbstractLiteral(AbstractLiteral::Integer(value))) => {
            i64::try_from(*value).map_err(|_| EvalError {
                expression: value.to_string(),
                message: "integer literal does not fit in i64".into(),
            })
        }
        Expression::Name(name) => match simple_name(name) {
            Some(ident) => env.get(&ident).ok_or_else(|| EvalError {
                expression: ident.clone(),
                message: format!("unresolved identifier '{ident}'"),
            }),
            None => Err(EvalError { expression: name.to_string(), message: "unsupported name".into() }),
        },
        Expression::Parenthesized(inner) => match &inner.item {
            ConditionalExpression::Simple(e) => eval_expression(e, env),
            ConditionalExpression::Conditional(_) => Err(EvalError {
                expression: inner.item.to_string(),
                message: "conditional expressions are not locally static integers".into(),
            }),
        },
        Expression::Qualified(q) => eval_expression(&q.expr.item, env),
        Expression::Unary(op, inner) => {
            let value = eval_expression(&inner.item, env)?;
            match op.item.item {
                Operator::Plus => Ok(value),
                Operator::Minus => value.checked_neg().ok_or_else(|| overflow(inner.item.to_string())),
                Operator::Abs => value.checked_abs().ok_or_else(|| overflow(inner.item.to_string())),
                other => Err(EvalError {
                    expression: format!("{other:?} {value}"),
                    message: "unsupported unary operator".into(),
                }),
            }
        }
        Expression::Binary(op, lhs, rhs) => {
            let a = eval_expression(&lhs.item, env)?;
            let b = eval_expression(&rhs.item, env)?;
            let text = format!("{a} {:?} {b}", op.item.item);
            match op.item.item {
                Operator::Plus => a.checked_add(b).ok_or_else(|| overflow(text)),
                Operator::Minus => a.checked_sub(b).ok_or_else(|| overflow(text)),
                Operator::Times => a.checked_mul(b).ok_or_else(|| overflow(text)),
                // Rust integer division truncates toward zero, like VHDL.
                Operator::Div => {
                    if b == 0 {
                        Err(EvalError { expression: text, message: "division by zero".into() })
                    } else {
                        a.checked_div(b).ok_or_else(|| overflow(text))
                    }
                }
                // VHDL `rem` has the sign of the dividend: Rust `%`.
                Operator::Rem => {
                    if b == 0 {
                        Err(EvalError { expression: text, message: "rem by zero".into() })
                    } else {
                        a.checked_rem(b).ok_or_else(|| overflow(text))
                    }
                }
                // VHDL `mod` has the sign of the divisor.
                Operator::Mod => {
                    if b == 0 {
                        Err(EvalError { expression: text, message: "mod by zero".into() })
                    } else {
                        let r = a.wrapping_rem(b);
                        Ok(if r != 0 && ((r < 0) != (b < 0)) { r + b } else { r })
                    }
                }
                Operator::Pow => {
                    if b < 0 {
                        Err(EvalError { expression: text, message: "negative exponent".into() })
                    } else {
                        let exp = u32::try_from(b).map_err(|_| overflow(text.clone()))?;
                        a.checked_pow(exp).ok_or_else(|| overflow(text))
                    }
                }
                other => Err(EvalError {
                    expression: text,
                    message: format!("unsupported binary operator {other:?}"),
                }),
            }
        }
        other => Err(EvalError { expression: other.to_string(), message: "unsupported expression".into() }),
    }
}

fn overflow(text: String) -> EvalError {
    EvalError { expression: text, message: "integer overflow".into() }
}

/// Parse one VHDL source into a design file, collecting parser diagnostics
/// together with their real source positions.
pub fn parse_source_detailed(
    name: &str,
    content: &str,
) -> (DesignFile, Vec<ElaborationDiagnostic>) {
    let parser = VHDLParser::new(VHDLStandard::VHDL2008);
    let source = Source::inline(Path::new(name), content);
    let mut diagnostics: Vec<vhdl_lang::Diagnostic> = Vec::new();
    let file = parser.parse_design_source(&source, &mut diagnostics);
    let details = diagnostics
        .iter()
        .map(|d| ElaborationDiagnostic {
            file: d.pos.source.file_name().to_string_lossy().into_owned(),
            // vhdl_lang positions are zero-based; the API contract is 1-based.
            line: d.pos.range.start.line + 1,
            column: d.pos.range.start.character + 1,
            message: d.message.clone(),
        })
        .collect();
    (file, details)
}

/// Parse one VHDL source into a design file, collecting parser diagnostics.
pub fn parse_source(name: &str, content: &str) -> (DesignFile, Vec<String>) {
    let (file, details) = parse_source_detailed(name, content);
    let messages = details
        .iter()
        .map(|d| format!("{}:{}:{}: {}", d.file, d.line, d.column, d.message))
        .collect();
    (file, messages)
}

/// Evaluate integer constant declarations in order into `env`.
fn constant_env<'a>(decls: impl IntoIterator<Item = &'a Declaration>, env: &mut GenericEnv) {
    for item in decls {
        if let Declaration::Object(obj) = item {
            if obj.class != ObjectClass::Constant {
                continue;
            }
            let Some(expr) = &obj.expression else { continue };
            let ConditionalExpression::Simple(expr) = &expr.item else { continue };
            if let Ok(value) = eval_expression(expr, env) {
                for ident in &obj.idents {
                    env.insert(&ident.tree.item.name_utf8(), value);
                }
            }
        }
    }
}

fn interface_objects(list: &Option<InterfaceList>) -> impl Iterator<Item = &vhdl_lang::ast::InterfaceObjectDeclaration> {
    list.iter().flat_map(|l| l.items.iter()).filter_map(|item| match item {
        InterfaceDeclaration::Object(obj) => Some(obj),
        _ => None,
    })
}

fn extract_generics(entity: &EntityDeclaration, env: &mut GenericEnv, overrides: &BTreeMap<String, i64>) -> Vec<GenericParam> {
    let mut out = Vec::new();
    for obj in interface_objects(&entity.generic_clause) {
        let ModeIndication::Simple(simple) = &obj.mode else { continue };
        let type_name = type_name_of(&simple.subtype_indication.type_mark.item);
        let (default_expr, default_value) = match &simple.expression {
            Some(expr) => {
                let ConditionalExpression::Simple(expr) = &expr.item else {
                    out.push(GenericParam {
                        name: obj.idents.first().map(|i| i.tree.item.name_utf8()).unwrap_or_default(),
                        type_name,
                        default_expr: Some(expr.to_string()),
                        default_value: None,
                    });
                    continue;
                };
                let value = eval_expression(expr, env).ok();
                (Some(expr.to_string()), value)
            }
            None => (None, None),
        };
        for ident in &obj.idents {
            let name = ident.tree.item.name_utf8();
            let value = overrides
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&name))
                .map(|(_, v)| *v)
                .or(default_value);
            if let Some(v) = value {
                env.insert(&name, v);
            }
            out.push(GenericParam {
                name,
                type_name: type_name.clone(),
                default_expr: default_expr.clone(),
                default_value: value,
            });
        }
    }
    out
}

fn array_range(constraint: &SubtypeConstraint) -> Option<(Expression, Expression, Direction)> {
    let SubtypeConstraint::Array(ranges, _) = constraint else { return None };
    let first = ranges.first()?;
    match &first.item {
        DiscreteRange::Range(Range::Range(rc)) => {
            Some(((rc.left_expr.item).clone(), (rc.right_expr.item).clone(), rc.direction))
        }
        DiscreteRange::Discrete(_, Some(Range::Range(rc))) => {
            Some(((rc.left_expr.item).clone(), (rc.right_expr.item).clone(), rc.direction))
        }
        _ => None,
    }
}

/// Width of a VHDL array range, honouring null ranges.
pub fn vector_width(left: i64, right: i64, downto: bool) -> i64 {
    if downto {
        if left >= right { left - right + 1 } else { 0 }
    } else if right >= left {
        right - left + 1
    } else {
        0
    }
}

fn extract_ports(entity: &EntityDeclaration, env: &GenericEnv) -> Vec<ElaboratedPort> {
    let mut out = Vec::new();
    for obj in interface_objects(&entity.port_clause) {
        let (direction, subtype) = match &obj.mode {
            ModeIndication::Simple(simple) => (
                simple.mode.as_ref().map(|m| PortDirection::from(m.item)).unwrap_or(PortDirection::In),
                Some(&simple.subtype_indication),
            ),
            ModeIndication::View(view) => (PortDirection::In, view.subtype_indication.as_ref().map(|(_, s)| s)),
        };
        let Some(subtype) = subtype else {
            for ident in &obj.idents {
                out.push(ElaboratedPort {
                    name: ident.tree.item.name_utf8(),
                    direction,
                    type_name: "view".into(),
                    type_text: format!("view {}", obj.mode),
                    left: None,
                    right: None,
                    downto: true,
                    width: None,
                    is_vector: false,
                    resolved: false,
                    warning: Some(format!("view-mode port '{}' has no subtype indication", ident.tree.item.name_utf8())),
                });
            }
            continue;
        };
        let type_name = type_name_of(&subtype.type_mark.item);
        let constraint_text = subtype.constraint.as_ref().map(|c| c.item.to_string()).unwrap_or_default();
        let type_text = format!("{}{}", subtype.type_mark, constraint_text);
        let mut left = None;
        let mut right = None;
        let mut downto = true;
        let mut resolved = true;
        let mut warning = None;
        let vector_type = matches!(
            type_name.to_ascii_lowercase().as_str(),
            "std_logic_vector" | "std_ulogic_vector" | "unsigned" | "signed" | "bit_vector"
        );
        let mut is_vector = vector_type;
        let mut width: Option<i64> = if vector_type { None } else { Some(1) };
        if let Some(constraint) = &subtype.constraint {
            match &constraint.item {
                SubtypeConstraint::Array(..) => {
                    is_vector = true;
                    match array_range(&constraint.item) {
                        Some((l, r, direction)) => {
                            let lv = eval_expression(&l, env);
                            let rv = eval_expression(&r, env);
                            match (lv, rv) {
                                (Ok(lv), Ok(rv)) => {
                                    left = Some(lv);
                                    right = Some(rv);
                                    downto = direction == Direction::Descending;
                                    width = Some(vector_width(lv, rv, downto));
                                }
                                (l, r) => {
                                    resolved = false;
                                    width = None;
                                    let lerr = l.err().map(|e| e.to_string());
                                    let rerr = r.err().map(|e| e.to_string());
                                    warning = Some(format!(
                                        "unresolved range for port '{}': {} {}",
                                        obj.idents.first().map(|i| i.tree.item.name_utf8()).unwrap_or_default(),
                                        lerr.unwrap_or_default(),
                                        rerr.unwrap_or_default()
                                    ));
                                }
                            }
                        }
                        None => {
                            resolved = false;
                            width = None;
                            warning = Some(format!(
                                "unsupported array range constraint for port '{}': {}",
                                obj.idents.first().map(|i| i.tree.item.name_utf8()).unwrap_or_default(),
                                constraint_text
                            ));
                        }
                    }
                }
                SubtypeConstraint::Range(range) => {
                    // Scalar subtype (e.g. `integer range 0 to 255`): keep the
                    // bounds as metadata, but the port is ONE value.
                    is_vector = false;
                    width = Some(1);
                    match range {
                        Range::Range(rc) => match (
                            eval_expression(&rc.left_expr.item, env),
                            eval_expression(&rc.right_expr.item, env),
                        ) {
                            (Ok(lv), Ok(rv)) => {
                                left = Some(lv);
                                right = Some(rv);
                                downto = rc.direction == Direction::Descending;
                            }
                            _ => {
                                resolved = false;
                                warning = Some(format!(
                                    "unresolved scalar range for port '{}': {}",
                                    obj.idents.first().map(|i| i.tree.item.name_utf8()).unwrap_or_default(),
                                    constraint_text
                                ));
                            }
                        },
                        Range::Attribute(_) => {
                            resolved = false;
                            warning = Some(format!(
                                "unsupported scalar range for port '{}': {}",
                                obj.idents.first().map(|i| i.tree.item.name_utf8()).unwrap_or_default(),
                                constraint_text
                            ));
                        }
                    }
                }
                SubtypeConstraint::Record(_) => {
                    is_vector = false;
                    resolved = false;
                    width = None;
                    warning = Some(format!(
                        "record subtype for port '{}' is not resolved",
                        obj.idents.first().map(|i| i.tree.item.name_utf8()).unwrap_or_default()
                    ));
                }
            }
        }
        for ident in &obj.idents {
            out.push(ElaboratedPort {
                name: ident.tree.item.name_utf8(),
                direction,
                type_name: type_name.clone(),
                type_text: type_text.clone(),
                left,
                right,
                downto,
                width,
                is_vector,
                resolved,
                warning: warning.clone(),
            });
        }
    }
    out
}

fn collect_instantiations(statements: &[vhdl_lang::ast::LabeledConcurrentStatement], out: &mut BTreeSet<String>) {
    for stmt in statements {
        match &stmt.statement.item {
            ConcurrentStatement::Instance(inst) => {
                let name = match &inst.unit {
                    InstantiatedUnit::Entity(name, _)
                    | InstantiatedUnit::Component(name)
                    | InstantiatedUnit::Configuration(name) => simple_name(&name.item),
                };
                if let Some(name) = name {
                    out.insert(name.to_ascii_lowercase());
                }
            }
            ConcurrentStatement::Block(block) => collect_instantiations(&block.statements, out),
            ConcurrentStatement::ForGenerate(gen) => collect_instantiations(&gen.body.statements, out),
            ConcurrentStatement::IfGenerate(gen) => {
                for alt in &gen.conds.conditionals {
                    collect_instantiations(&alt.item.statements, out);
                }
                if let Some((body, _)) = &gen.conds.else_item {
                    collect_instantiations(&body.statements, out);
                }
            }
            ConcurrentStatement::CaseGenerate(gen) => {
                for alt in &gen.sels.alternatives {
                    collect_instantiations(&alt.item.statements, out);
                }
            }
            _ => {}
        }
    }
}

fn architecture_instantiations(arch: &ArchitectureBody) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    collect_instantiations(&arch.statements, &mut out);
    out
}

/// Parse and elaborate a set of VHDL source files.
pub fn elaborate(files: &[(String, String)], options: &ElaborationOptions) -> ElaborationResult {
    let mut result = ElaborationResult::default();
    let mut entities: Vec<ElaboratedEntity> = Vec::new();
    let mut instantiation_graph: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    let parsed: Vec<(String, DesignFile)> = files
        .iter()
        .map(|(file_name, content)| {
            let (design_file, details) = parse_source_detailed(file_name, content);
            result.diagnostics.extend(
                details
                    .iter()
                    .map(|d| format!("{}:{}:{}: {}", d.file, d.line, d.column, d.message)),
            );
            result.diagnostic_details.extend(details);
            (file_name.clone(), design_file)
        })
        .collect();

    // Pass 1: package constants are visible to every entity in this call.
    let mut package_env = GenericEnv::default();
    for (_, design_file) in &parsed {
        for (_, unit) in &design_file.design_units {
            if let AnyDesignUnit::Primary(AnyPrimaryUnit::Package(pkg)) = unit {
                constant_env(pkg.decl.iter().map(|i| &i.item), &mut package_env);
            }
        }
    }

    // Pass 2: entities and architectures.
    for (file_name, design_file) in &parsed {
        for (_, unit) in &design_file.design_units {
            match unit {
                AnyDesignUnit::Primary(AnyPrimaryUnit::Entity(entity)) => {
                    let mut env = package_env.clone();
                    let generics = extract_generics(entity, &mut env, &options.generics);
                    constant_env(entity.decl.iter().map(|i| &i.item), &mut env);
                    let ports = extract_ports(entity, &env);
                    for p in &ports {
                        if let Some(w) = &p.warning {
                            result.warnings.push(w.clone());
                        }
                    }
                    entities.push(ElaboratedEntity {
                        name: entity.ident.tree.item.name_utf8(),
                        file: file_name.clone(),
                        ports,
                        generics,
                        instantiates: BTreeSet::new(),
                    });
                }
                AnyDesignUnit::Secondary(AnySecondaryUnit::Architecture(arch)) => {
                    let owner = arch.entity_name.item.item.name_utf8().to_ascii_lowercase();
                    let targets = architecture_instantiations(arch);
                    instantiation_graph.entry(owner).or_default().extend(targets);
                }
                _ => {}
            }
        }
    }

    for entity in &mut entities {
        if let Some(targets) = instantiation_graph.get(&entity.name.to_ascii_lowercase()) {
            entity.instantiates = targets.clone();
        }
    }

    result.top = select_top_entity(&entities, options.top.as_deref(), options.board.as_ref()).map(|e| e.name.clone());
    result.entities = entities;
    result
}

/// Board pin count used as a top-entity tie-breaker (mirrors the Python
/// heuristic: exact pin-map names first, then peripheral-role substrings).
pub fn board_pin_count(entity: &ElaboratedEntity, board: &BoardProfile) -> usize {
    let mut count = 0usize;
    for port in &entity.ports {
        let upper = port.name.to_ascii_uppercase();
        let exact = board.pin_entry(&upper).map(|p| p.pins().len()).unwrap_or(0);
        if exact > 0 {
            count += exact;
            continue;
        }
        let has = |prefix: &str| board.bus_pins(prefix).len();
        let matched = if upper.contains("LED") {
            has("LED")
        } else if upper.contains("SEG") || upper.contains("SEVEN") || upper.contains("HEX") || upper.contains("DISPLAY") {
            has("SEG")
        } else if upper.contains("DIG") || upper.contains("TUBE") {
            has("DIG")
        } else if upper.contains("KEY") || upper.contains("BTN") || upper.contains("BUTTON") || upper.contains("SW") || upper.contains("DIP") {
            has("KEY")
        } else if upper.contains("CLK") || upper.contains("CLOCK") {
            board.clock_port().map(|_| 1).unwrap_or(0)
        } else {
            0
        };
        if matched > 0 {
            count += matched;
        }
    }
    count
}

/// Mirror of `backend/simulator.py:_select_entity`.
pub fn select_top_entity<'a>(
    entities: &'a [ElaboratedEntity],
    requested: Option<&str>,
    board: Option<&BoardProfile>,
) -> Option<&'a ElaboratedEntity> {
    if let Some(req) = requested {
        if let Some(found) = entities.iter().find(|e| e.name.eq_ignore_ascii_case(req)) {
            return Some(found);
        }
    }
    let mut candidates: Vec<&ElaboratedEntity> = entities
        .iter()
        .filter(|e| !e.name.to_ascii_lowercase().starts_with("tb_"))
        .collect();
    if candidates.is_empty() {
        candidates = entities.iter().collect();
    }
    if candidates.is_empty() {
        return None;
    }
    if candidates.len() > 1 {
        let names: BTreeSet<String> = candidates.iter().map(|e| e.name.to_ascii_lowercase()).collect();
        let mut referenced: BTreeSet<String> = BTreeSet::new();
        for e in &candidates {
            if names.contains(&e.name.to_ascii_lowercase()) {
                referenced.extend(e.instantiates.iter().cloned());
            }
        }
        let roots: Vec<&ElaboratedEntity> = candidates
            .iter()
            .copied()
            .filter(|e| !referenced.contains(&e.name.to_ascii_lowercase()))
            .collect();
        if roots.len() == 1 {
            return roots.first().copied();
        }
        if roots.len() > 1 {
            candidates = roots;
        }
    }
    if candidates.len() > 1 {
        let best = candidates.iter().copied().max_by_key(|e| {
            let pins = board.map(|b| board_pin_count(e, b)).unwrap_or(0);
            (if e.instantiates.is_empty() { 0 } else { 1 }, pins)
        })?;
        let pins = board.map(|b| board_pin_count(best, b)).unwrap_or(0);
        if !best.instantiates.is_empty() || pins > 0 {
            return Some(best);
        }
    }
    candidates.first().copied()
}

const CLOCK_NAMES: &[&str] = &[
    "clk", "clock", "clk50", "clk_50", "clk50m", "clk_50m", "clock50", "clock_50",
    "clock50m", "clock_50m", "sysclk", "sys_clk", "clk_in", "clk_i", "clock_in",
    "clock_i", "mclk", "master_clk", "master_clock", "inclk0", "inclk",
];

const RESET_NAMES: &[&str] = &[
    "rst", "reset", "rst_n", "reset_n", "nreset", "nrst", "areset", "arst",
    "aresetn", "resetn", "rstn", "reset_async", "por",
];

fn is_scalar_logic(port: &ElaboratedPort) -> bool {
    let t = port.type_name.to_ascii_lowercase();
    matches!(t.as_str(), "std_logic" | "std_ulogic" | "bit")
}

/// All input ports that look like clocks, in declaration order.
pub fn detect_clocks(entity: &ElaboratedEntity) -> Vec<&ElaboratedPort> {
    let mut found = Vec::new();
    for port in &entity.ports {
        if port.direction != PortDirection::In || !is_scalar_logic(port) {
            continue;
        }
        let name = port.name.to_ascii_lowercase();
        let exact = CLOCK_NAMES.contains(&name.as_str())
            || is_numbered_clock(&name);
        let stem = (name.starts_with("clk") || name.starts_with("clock"))
            && !name.ends_with("en")
            && !name.ends_with("enable")
            && !name.ends_with("out")
            && !name.ends_with("by")
            && !name.ends_with("div")
            && !name.ends_with("gate");
        if exact || stem {
            found.push(port);
        }
    }
    found
}

fn is_numbered_clock(name: &str) -> bool {
    let rest = name.strip_prefix("sys_").or_else(|| name.strip_prefix("sys")).unwrap_or(name);
    let Some(rest) = rest.strip_prefix("clk") else { return false };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    !digits.is_empty() && rest[digits.len()..].chars().all(|c| c.is_ascii_alphabetic())
}

pub fn detect_clock(entity: &ElaboratedEntity) -> Option<&ElaboratedPort> {
    detect_clocks(entity).into_iter().next()
}

fn is_active_low(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    if n.ends_with("_n") || (n.ends_with('n') && n.contains("reset")) {
        return true;
    }
    if n.starts_with('n') && (n.contains("reset") || n == "nrst") {
        return true;
    }
    matches!(n.as_str(), "aresetn" | "resetn" | "rstn" | "nreset" | "nrst")
}

/// Detect the reset port and whether it is active-high, mirroring the Python
/// heuristic but consulting the board profile's reset port/polarity.
pub fn detect_reset<'a>(entity: &'a ElaboratedEntity, board: Option<&BoardProfile>) -> Option<(&'a ElaboratedPort, bool)> {
    for port in &entity.ports {
        if port.direction != PortDirection::In || !is_scalar_logic(port) {
            continue;
        }
        let name = port.name.to_ascii_lowercase();
        // The board profile wins over the generic name heuristic: a board
        // whose reset net is called "RESET" but is active-low must be driven
        // active-low even though a bare "reset" normally means active-high.
        if let Some(board) = board {
            if let Some(bp) = board.reset_port() {
                if name == bp.to_ascii_lowercase() {
                    return Some((port, !board.reset_active_low()));
                }
            }
        }
        if RESET_NAMES.contains(&name.as_str()) {
            return Some((port, !is_active_low(&port.name)));
        }
    }
    None
}

/// VHDL `to_X01` electrical resolution: weak `H`→`1`, `L`→`0`,
/// everything X-ish (`U/X/Z/W/-`)→`X`, `0`/`1` unchanged.
pub fn to_x01(value: char) -> char {
    match value.to_ascii_uppercase() {
        '0' | 'L' => '0',
        '1' | 'H' => '1',
        _ => 'X',
    }
}

/// True when the resolved value is electrically high.
pub fn is_high(value: char) -> bool {
    to_x01(value) == '1'
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::BoardRegistry;
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn board() -> BoardProfile {
        BoardRegistry::load(&repo_root()).unwrap().default_board().unwrap().clone()
    }

    fn one(name: &str, src: &str) -> ElaborationResult {
        elaborate(&[(name.to_owned(), src.to_owned())], &ElaborationOptions::default())
    }

    #[test]
    fn generic_dependent_width() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity acc is generic(NDIG: integer := 4; NSEG: integer := 8);
  port(clk: in std_logic; seg: out std_logic_vector(NSEG-1 downto 0);
       dig: out std_logic_vector(NDIG-1 downto 0)); end;
architecture rtl of acc is begin seg <= (others => '0'); dig <= (others => '0'); end;
"#;
        let res = one("acc.vhd", src);
        let e = &res.entities[0];
        assert_eq!(e.port("seg").unwrap().width, Some(8));
        assert_eq!(e.port("dig").unwrap().width, Some(4));
        assert_eq!(e.port("seg").unwrap().type_name, "std_logic_vector");
        assert_eq!(res.top.as_deref(), Some("acc"));
    }

    #[test]
    fn runtime_generic_override_changes_widths() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity acc is generic(NSEG: integer := 8);
  port(seg: out std_logic_vector(NSEG-1 downto 0)); end;
architecture rtl of acc is begin seg <= (others => '0'); end;
"#;
        let mut opts = ElaborationOptions::default();
        opts.generics.insert("NSEG".into(), 16);
        let res = elaborate(&[("acc.vhd".into(), src.into())], &opts);
        assert_eq!(res.entities[0].port("seg").unwrap().width, Some(16));
    }

    #[test]
    fn power_expression_width() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity pw is generic(WIDTH: integer := 4);
  port(q: out std_logic_vector(2**WIDTH-1 downto 0)); end;
architecture rtl of pw is begin q <= (others => '0'); end;
"#;
        assert_eq!(one("pw.vhd", src).entities[0].port("q").unwrap().width, Some(16));
    }

    #[test]
    fn vhdl_integer_semantics() {
        let mk = |expr: &str| {
            let src = format!(
                "library ieee; use ieee.std_logic_1164.all;\nentity neg is generic(A: integer := -7; B: integer := 2);\n port(p: out std_logic_vector(({expr}) downto 0)); end;\narchitecture rtl of neg is begin p <= (others => '0'); end;\n"
            );
            let res = one("neg.vhd", &src);
            let p = res.entities[0].port("p").unwrap();
            (p.left, p.right, p.width)
        };
        // -3 downto 0 is a NULL range in VHDL -> width 0.
        assert_eq!(mk("A / B"), (Some(-3), Some(0), Some(0))); // trunc toward zero
        assert_eq!(mk("A rem B"), (Some(-1), Some(0), Some(0))); // sign of dividend, null range
        assert_eq!(mk("A mod B"), (Some(1), Some(0), Some(2))); // sign of divisor
        assert_eq!(mk("abs(A)"), (Some(7), Some(0), Some(8)));
        assert_eq!(mk("A ** 2"), (Some(49), Some(0), Some(50)));
    }

    #[test]
    fn ulogic_signed_unsigned_types() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity types is port(
  a: in std_ulogic; b: in std_ulogic_vector(3 downto 0);
  c: in signed(5 downto 0); d: out unsigned(1 downto 0)); end;
architecture rtl of types is begin d <= (others => '0'); end;
"#;
        let e = &one("types.vhd", src).entities[0];
        assert_eq!(e.port("a").unwrap().type_name, "std_ulogic");
        assert_eq!(e.port("b").unwrap().width, Some(4));
        assert_eq!(e.port("c").unwrap().width, Some(6));
        assert_eq!(e.port("d").unwrap().width, Some(2));
        assert_eq!(e.port("d").unwrap().direction, PortDirection::Out);
    }

    #[test]
    fn multi_entity_top_selection_uses_instantiation_graph() {
        let src = r#"
entity leaf is port(a: in std_logic; y: out std_logic); end;
architecture rtl of leaf is begin y <= a; end;
entity mid is port(a: in std_logic; y: out std_logic); end;
architecture rtl of mid is begin u: entity work.leaf port map(a => a, y => y); end;
entity top is port(a: in std_logic; y: out std_logic); end;
architecture rtl of top is begin u: entity work.mid port map(a => a, y => y); end;
"#;
        let res = elaborate(&[("multi.vhd".into(), src.into())], &ElaborationOptions::default());
        assert_eq!(res.top.as_deref(), Some("top"));
    }

    #[test]
    fn real_repo_example_parses() {
        let path = repo_root().join("examples/counter.vhd");
        let text = std::fs::read_to_string(path).unwrap();
        let res = one("counter.vhd", &text);
        assert!(!res.entities.is_empty());
        let e = &res.entities[0];
        assert!(!e.ports.is_empty());
    }

    #[test]
    fn clock_and_reset_detection() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity clkres is port(clk: in std_logic; rst_n: in std_logic; q: out std_logic); end;
architecture rtl of clkres is begin q <= clk and rst_n; end;
"#;
        let res = one("clkres.vhd", src);
        let e = &res.entities[0];
        assert_eq!(detect_clock(e).unwrap().name, "clk");
        let (port, active_high) = detect_reset(e, Some(&board())).unwrap();
        assert_eq!(port.name, "rst_n");
        assert!(!active_high);
    }

    #[test]
    fn x01_resolution() {
        assert_eq!(to_x01('H'), '1');
        assert_eq!(to_x01('L'), '0');
        assert_eq!(to_x01('U'), 'X');
        assert_eq!(to_x01('Z'), 'X');
        assert_eq!(to_x01('1'), '1');
        assert!(is_high('H'));
        assert!(!is_high('L'));
    }

    #[test]
    fn scalar_range_keeps_bounds_but_width_one() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity scal is port(n: out integer range 0 to 255); end;
architecture rtl of scal is begin n <= 0; end;
"#;
        let p = one("scal.vhd", src).entities[0].port("n").cloned().unwrap();
        assert_eq!(p.width, Some(1));
        assert!(!p.is_vector);
        assert_eq!(p.left, Some(0));
        assert_eq!(p.right, Some(255));
    }

    #[test]
    fn null_vector_range_has_zero_width() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity nul is generic(N: integer := 0);
  port(seg: out std_logic_vector(N-1 downto 0)); end;
architecture rtl of nul is begin seg <= (others => '0'); end;
"#;
        let p = one("nul.vhd", src).entities[0].port("seg").cloned().unwrap();
        assert_eq!(p.left, Some(-1));
        assert_eq!(p.right, Some(0));
        assert_eq!(p.width, Some(0));
        assert!(p.is_vector);
        // Ascending null range: 0 to -1.
        let src_to = src.replace("N-1 downto 0", "0 to N-1");
        let p_to = one("nul2.vhd", &src_to).entities[0].port("seg").cloned().unwrap();
        assert_eq!(p_to.width, Some(0));
        assert!(!p_to.downto);
    }

    #[test]
    fn package_constants_resolve_port_ranges() {
        let pkg = "package widths is constant WIDTH : integer := 12; end package;";
        let ent = r#"
library ieee; use ieee.std_logic_1164.all;
entity uses_pkg is port(q: out std_logic_vector(WIDTH-1 downto 0)); end;
architecture rtl of uses_pkg is begin q <= (others => '0'); end;
"#;
        let res = elaborate(
            &[("pkg.vhd".into(), pkg.into()), ("ent.vhd".into(), ent.into())],
            &ElaborationOptions::default(),
        );
        assert_eq!(res.entities[0].port("q").unwrap().width, Some(12));
    }

    #[test]
    fn board_reset_polarity_wins_over_name_heuristic() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity rstp is port(RESET: in std_logic; q: out std_logic); end;
architecture rtl of rstp is begin q <= RESET; end;
"#;
        let res = one("rstp.vhd", src);
        let e = &res.entities[0];
        // No board: a bare "RESET" is active-high by the generic heuristic.
        assert!(detect_reset(e, None).unwrap().1);
        // Board profile says the reset key is active-low -> active-high=false.
        let mut profile = board();
        profile.board.reset_port = Some("RESET".into());
        profile.board.reset_active_low = Some(true);
        assert!(!detect_reset(e, Some(&profile)).unwrap().1);
    }

    #[test]
    fn unresolved_range_is_flagged_not_silently_one() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity bad is generic(N: integer := 4);
  port(q: out std_logic_vector(foo(N) downto 0)); end;
architecture rtl of bad is begin q <= (others => '0'); end;
"#;
        let res = one("bad.vhd", src);
        let p = res.entities[0].port("q").unwrap();
        assert!(!p.resolved);
        assert!(p.warning.is_some());
        assert_eq!(p.width, None);
    }
}
