use super::{
    AggregateKind, Expr, FromItem, Item, Output, Query, RangeKind, RangeScan, Relation, Result,
    RowCount, Term, Token, Type, Value,
};
use crate::Binding;

#[derive(Clone, Copy, Default)]
pub(crate) enum ExplainOutput {
    #[default]
    PhysicalOnly,
    OptimizedOnly,
    All,
}

// Single-input operators in data flow order. Estimates are not emptiness proofs.
enum Op {
    Scan(RangeKind, i128),
    Filter {
        expression: String,
        folded: String,
        constant: Option<bool>,
    },
    Sum(String),
    Project {
        expression: String,
        identity: bool,
        pushed_limit: bool,
    },
    Limit(usize),
    Empty,
}

const UNSUPPORTED: &str = "unsupported EXPLAIN operator";

impl Expr {
    // Opt in only known pure scalar operations. In particular, binding a range
    // or a LIMIT normally evaluates its arguments, including volatile calls.
    pub(super) fn plan_constant(&self) -> bool {
        use Expr::*;
        match self {
            Case(case) => case.all_expressions(Self::plan_constant),
            Regex(call) => call.args.iter().all(Self::plan_constant),
            In(p) => p.plan_constant(),
            Literal(_) | Parameter(_) | Variable(_) | Threads(_) => true,
            Neg(x) | Abs(x) | Cast(x, _) | Not(x) | IsNull(x, _) => x.plan_constant(),
            Coalesce(args, _) | Concat(args) | Like(_, args) => {
                args.iter().all(Self::plan_constant)
            }
            Between(args) => args.iter().all(Self::plan_constant),
            Binary(x, _, y) | And(x, y) | Or(x, y) | NullIf(x, y) => {
                x.plan_constant() && y.plan_constant()
            }
            _ => false,
        }
    }

    fn plan_operand(&self, column: &str) -> Result<String> {
        let label = self.plan_label(column)?;
        if matches!(
            self,
            Self::Binary(..) | Self::And(..) | Self::Or(..) | Self::IsNull(..) | Self::Between(..)
        ) {
            Ok(format!("({label})"))
        } else {
            Ok(label)
        }
    }

    fn plan_label(&self, column: &str) -> Result<String> {
        match self {
            Self::Slot(0) => Ok(column.into()),
            Self::Cast(x, ty) => Ok(format!(
                "CAST({} AS {})",
                x.plan_label(column)?,
                ty.sql_name()?
            )),
            Self::IsNull(x, not) => Ok(format!(
                "{} IS {}NULL",
                x.plan_operand(column)?,
                if *not { "NOT " } else { "" }
            )),
            Self::Literal(Value::Null) => Ok("NULL".into()),
            Self::Literal(Value::Bool(b)) => Ok(b.to_string()),
            Self::Not(x) => Ok(format!("NOT {}", x.plan_operand(column)?)),
            Self::Neg(x) => Ok(format!("-({})", x.plan_label(column)?)),
            Self::Abs(x) => Ok(format!("abs({})", x.plan_label(column)?)),
            Self::And(l, r) | Self::Or(l, r) => {
                let op = if matches!(self, Self::And(..)) {
                    "AND"
                } else {
                    "OR"
                };
                Ok(format!(
                    "{} {op} {}",
                    l.plan_operand(column)?,
                    r.plan_operand(column)?
                ))
            }
            Self::Between(args) => {
                let [v, l, r] = args.as_ref();
                Ok(format!(
                    "{} BETWEEN {} AND {}",
                    v.plan_operand(column)?,
                    l.plan_operand(column)?,
                    r.plan_operand(column)?
                ))
            }
            Self::Binary(l, op, r) => Ok(format!(
                "{} {op} {}",
                l.plan_operand(column)?,
                r.plan_operand(column)?
            )),
            _ => self.default_sql(),
        }
    }

    fn plan_filter(&self, column: &str, types: &[Type]) -> Result<Op> {
        let folded = self.plan_label(column)?;
        let expression = if matches!(self, Expr::Literal(_)) && self.ty(types) != Type::Bool {
            format!("CAST({folded} AS BOOLEAN)")
        } else if let Expr::Binary(
            l,
            op @ (Token::Eq | Token::Neq | Token::Lt | Token::LtEq | Token::Gt | Token::GtEq),
            r,
        ) = self
        {
            let common = l.ty(types).common(r.ty(types));
            let operand = |x: &Expr| -> Result<String> {
                let label = x.plan_operand(column)?;
                if matches!(x, Expr::Literal(_)) && common.integer() {
                    Ok(format!("CAST({label} AS {})", common.sql_name()?))
                } else {
                    Ok(label)
                }
            };
            format!("{} {op} {}", operand(l)?, operand(r)?)
        } else {
            folded.clone()
        };
        let constant = self
            .plan_constant()
            .then(|| self.matches_filter(&[], true))
            .transpose()?;
        Ok(Op::Filter {
            expression,
            folded,
            constant,
        })
    }
}

// Derived bindings use the executor's output name, not the displayed SQL.
struct PlanColumn {
    name: String,
    label: String,
    ty: Type,
}

impl PlanColumn {
    fn projected(alias: Option<String>, name: String, label: String, ty: Type) -> Self {
        match alias {
            Some(label) => Self {
                name: label.to_ascii_lowercase(),
                label,
                ty,
            },
            None => Self { name, label, ty },
        }
    }
}

impl Query {
    fn bind_plan(self, ops: &mut Vec<Op>) -> Result<PlanColumn> {
        let [
            Term::Select {
                distinct: false,
                items,
                sources,
                mut filter,
                group: None,
                qualify: None,
            },
        ]: [Term; 1] = self.terms.try_into().map_err(|_| UNSUPPORTED)?
        else {
            return Err(UNSUPPORTED.into());
        };
        let [source]: [FromItem; 1] = sources.try_into().map_err(|_| UNSUPPORTED)?;
        let [item]: [Item; 1] = items.try_into().map_err(|_| UNSUPPORTED)?;
        if !self.inputs.is_empty()
            || !self.order.is_empty()
            || self.offset.is_some()
            || !source.joins.is_empty()
            || source.first.columns.len() > 1
        {
            return Err(UNSUPPORTED.into());
        }
        let qualifier = source.first.qualifier().map(str::to_owned);
        let mut input = match source.first.relation {
            Relation::Range(kind, args, _) if args.iter().all(Expr::plan_constant) => {
                let scan = RangeScan::bind(kind, args)?;
                ops.push(Op::Scan(scan.kind, scan.cardinality()));
                PlanColumn {
                    name: kind.name().into(),
                    label: kind.name().into(),
                    ty: Type::BigInt,
                }
            }
            Relation::Derived(query) => query.bind_plan(ops)?,
            _ => return Err(UNSUPPORTED.into()),
        };
        if let Some(name) = source.first.columns.into_iter().next() {
            input.label = name.clone();
            input.name = name.to_ascii_lowercase();
        }
        let names = [Binding::new(qualifier.clone(), input.name.clone(), 0)];
        let types = [input.ty];
        if let Some(predicate) = &mut filter {
            predicate.bind(&names, &types)?;
            ops.push(predicate.plan_filter(&input.label, &types)?);
        }
        let (output, identity) = match item {
            Item::QualifiedStar(q) if qualifier.as_ref() != Some(&q) => {
                return Err("unknown qualifier".into());
            }
            Item::Star | Item::QualifiedStar(_) => (input, true),
            Item::Expression(mut expr, alias) => {
                expr.bind(&names, &types)?;
                let identity = matches!(expr, Expr::Slot(0));
                let name = if identity { input.name } else { "expr0".into() };
                let label = expr.plan_label(&input.label)?;
                (
                    PlanColumn::projected(alias, name, label, expr.ty(&types)),
                    identity,
                )
            }
            Item::Aggregate(mut agg, alias)
                if matches!(agg.kind, AggregateKind::Sum) && !agg.distinct =>
            {
                agg.arg.bind(&names, &types)?;
                let ty = agg.bind_type(agg.arg.ty(&types))?;
                let arg = agg.arg.plan_label(&input.label)?;
                let label = format!("sum({arg})");
                ops.push(Op::Sum(arg));
                (
                    PlanColumn::projected(alias, "expr0".into(), label, ty),
                    true,
                )
            }
            _ => return Err(UNSUPPORTED.into()),
        };
        ops.push(Op::Project {
            expression: output.label.clone(),
            identity,
            pushed_limit: false,
        });
        if let Some(limit) = self.limit {
            if matches!(&limit, RowCount::Expression(x) if !x.plan_constant()) {
                return Err("expected constant LIMIT".into());
            }
            ops.push(Op::Limit(limit.count(usize::MAX, false)?));
        }
        Ok(output)
    }

    pub(super) fn explain(self, mode: ExplainOutput) -> Result<Output> {
        let mut plan = vec![];
        self.bind_plan(&mut plan)?;
        let mut rows = vec![];
        let mut emit =
            |key: &str, boxes| rows.push(vec![Value::Text(key.into()), Value::Text(render(boxes))]);
        if matches!(mode, ExplainOutput::All) {
            emit("logical_plan", logical(&plan, false));
        }
        let optimized = optimize(plan);
        if !matches!(mode, ExplainOutput::PhysicalOnly) {
            emit("logical_opt", logical(&optimized, true));
        }
        if !matches!(mode, ExplainOutput::OptimizedOnly) {
            emit("physical_plan", physical(&optimized));
        }
        Ok(Output {
            names: vec!["explain_key".into(), "explain_value".into()],
            rows,
        })
    }
}

fn optimize(plan: Vec<Op>) -> Vec<Op> {
    let mut result = vec![];
    let mut upper_bound = i128::MAX;
    for op in plan {
        match op {
            Op::Filter {
                constant: Some(false),
                ..
            }
            | Op::Limit(0) => {
                result.clear();
                result.push(Op::Empty);
            }
            Op::Filter {
                constant: Some(true),
                ..
            } => (),
            // An ungrouped aggregate still produces one row on an empty input.
            Op::Sum(_) => {
                upper_bound = 1;
                result.push(op);
            }
            Op::Scan(_, count) => {
                upper_bound = count;
                result.push(op);
            }
            _ if matches!(result.last(), Some(Op::Empty)) => (),
            Op::Limit(n) => {
                // DuckDB pushes small limits below projections before statistics
                // propagation removes limits above a known maximum.
                let push = n < 8192 && matches!(result.last(), Some(Op::Project { .. }));
                if push && let Some(Op::Project { pushed_limit, .. }) = result.last_mut() {
                    *pushed_limit = true;
                }
                if n as i128 <= upper_bound {
                    upper_bound = n as i128;
                    result.insert(result.len() - usize::from(push), op);
                }
            }
            _ => result.push(op),
        }
    }
    result
}

struct PlanBox {
    title: &'static str,
    lines: Vec<String>,
}

impl PlanBox {
    fn new(title: &'static str) -> Self {
        Self {
            title,
            lines: vec![],
        }
    }

    fn field(&mut self, key: &str, value: &str) {
        let line = format!("{key}: {value}");
        if line.chars().count() > 40 {
            self.lines.push(format!("{key}:"));
            self.lines.push(value.to_owned());
        } else {
            self.lines.push(line);
        }
    }

    fn estimate(&mut self, count: u64) {
        // The pin stores estimates as idx_t, with its maximum meaning unknown.
        if count != u64::MAX {
            let unit = if count == 1 { "row" } else { "rows" };
            let mut digits = count.to_string();
            for i in (1..=digits.len()).rev().step_by(3).skip(1) {
                digits.insert(i, ',');
            }
            self.lines.push(format!("~{digits} {unit}"));
        }
    }
}

impl RangeKind {
    fn title(self) -> &'static str {
        match self {
            Self::Range => "Range",
            Self::GenerateSeries => "Generate Series",
        }
    }
}

impl Op {
    fn estimate(&self, input: u64) -> u64 {
        match self {
            Op::Scan(_, count) => {
                // Cap the floating-point estimate by the exact scan bound.
                let count = u64::try_from(*count).unwrap_or(0);
                count.min(count as f64 as u64)
            }
            Op::Project {
                pushed_limit: true, ..
            } => 0,
            Op::Project { .. } => input,
            Op::Filter { .. } => (input / 5).max(1).min(input),
            Op::Sum(_) => 1,
            // The pin reports a zero estimate even for positive streaming limits.
            Op::Limit(_) | Op::Empty => 0,
        }
    }
}

fn logical(plan: &[Op], optimized: bool) -> Vec<PlanBox> {
    let mut rows = 0;
    let mut boxes = vec![];
    for op in plan {
        rows = op.estimate(rows);
        let (title, expression) = match op {
            Op::Scan(kind, _) => (kind.title(), None),
            Op::Filter {
                expression, folded, ..
            } => (
                "Filter",
                Some(if optimized {
                    folded.clone()
                } else {
                    expression.clone()
                }),
            ),
            Op::Sum(arg) => ("Aggregate", Some(format!("sum({arg})"))),
            Op::Project { expression, .. } => ("Projection", Some(expression.clone())),
            Op::Limit(_) => ("Limit", None),
            Op::Empty => ("Empty Result", None),
        };
        let mut node = PlanBox::new(title);
        if let Some(expression) = expression {
            node.field("Expressions", &expression);
        }
        if optimized && !matches!(op, Op::Limit(_)) {
            node.estimate(rows);
        }
        boxes.push(node);
    }
    boxes
}

fn physical(plan: &[Op]) -> Vec<PlanBox> {
    let mut rows = 0;
    let mut boxes = vec![];
    for op in plan {
        let mut node = match op {
            Op::Scan(kind, _) => {
                let mut scan = PlanBox::new(kind.title());
                scan.field("Function", &kind.name().to_ascii_uppercase());
                scan
            }
            Op::Filter { folded, .. } => {
                let mut filter = PlanBox::new("Filter");
                filter.field("Expression", folded);
                filter
            }
            Op::Sum(arg) => {
                let mut input = PlanBox::new("Projection");
                input.field("Projections", arg);
                input.estimate(rows);
                boxes.push(input);
                let mut aggregate = PlanBox::new("Ungrouped Aggregate");
                aggregate.field("Aggregates", "sum(#0)");
                aggregate
            }
            Op::Project { identity: true, .. } => continue,
            Op::Project { expression, .. } => {
                let mut projection = PlanBox::new("Projection");
                projection.field("Projections", expression);
                projection
            }
            Op::Limit(n) => {
                let mut limit = PlanBox::new("Streaming Limit");
                limit.field("Limit", &n.to_string());
                limit
            }
            Op::Empty => {
                boxes.push(PlanBox::new("Empty Result"));
                continue;
            }
        };
        rows = op.estimate(rows);
        node.estimate(rows);
        boxes.push(node);
    }
    boxes
}

fn render(boxes: Vec<PlanBox>) -> String {
    use std::fmt::Write;
    let width = boxes
        .iter()
        .map(|node| {
            let body = node
                .lines
                .iter()
                .map(|s| s.chars().count() + 2)
                .max()
                .unwrap_or(0);
            body.max(node.title.len() + 4)
        })
        .max()
        .unwrap();
    let center = width / 2;
    let mut result = String::new();
    let last = boxes.len() - 1;
    for (index, node) in boxes.into_iter().rev().enumerate() {
        write!(result, "╭─ {} ", node.title).unwrap();
        for i in node.title.len() + 3..width {
            result.push(if index > 0 && i == center {
                '┴'
            } else {
                '─'
            });
        }
        result.push_str("╮\n");
        for line in node.lines {
            writeln!(result, "│ {line:width$} │", width = width - 2).unwrap();
        }
        result.push('╰');
        for i in 0..width {
            result.push(if index != last && i == center {
                '┬'
            } else {
                '─'
            });
        }
        result.push_str("╯\n");
    }
    result
}
