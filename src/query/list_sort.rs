use super::{NullPlacement, Parser, Result, SortKey, Token, Type, Value};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ListOrder {
    Sort,
    Reverse,
    Grade,
}

#[derive(Clone)]
pub(crate) struct ListSort {
    key: SortKey<()>,
    op: ListOrder,
    null_option: bool,
}

impl Parser {
    pub(crate) fn list_sort_start(&mut self) -> Option<ListOrder> {
        if self.function("list_sort") || self.function("array_sort") {
            Some(ListOrder::Sort)
        } else if self.function("list_reverse_sort") || self.function("array_reverse_sort") {
            Some(ListOrder::Reverse)
        } else if self.function("list_grade_up")
            || self.function("array_grade_up")
            || self.function("grade_up")
        {
            Some(ListOrder::Grade)
        } else {
            None
        }
    }

    fn sort_option(&mut self) -> Result<Option<String>> {
        if !self.eat(Token::Comma) {
            return Ok(Some("default".into()));
        }
        if self.keyword("null") {
            return Ok(None);
        }
        match self.tokens.next() {
            Some(Token::SingleQuotedString(s)) => Ok(Some(s.to_ascii_lowercase())),
            _ => Err("expected literal list sort option".into()),
        }
    }

    pub(crate) fn list_sort_end(&mut self, op: ListOrder) -> Result<ListSort> {
        let direction = if op == ListOrder::Reverse {
            Some("desc".into())
        } else {
            self.sort_option()?
        };
        let descending = match direction.as_deref() {
            Some("asc" | "ascending" | "default" | "order_default") | None => false,
            Some("desc" | "descending") => true,
            _ => return Err("invalid list sort direction".into()),
        };
        let placement = self.sort_option()?;
        let null_order = match placement.as_deref() {
            Some("nulls first" | "nulls_first") => NullPlacement::Explicit(true),
            Some("nulls last" | "nulls_last") => NullPlacement::Explicit(false),
            Some("default" | "order_default") | None => {
                NullPlacement::Session(self.current_null_order.get_or_insert_default().clone())
            }
            _ => return Err("invalid list sort null order".into()),
        };
        self.expect(Token::RParen)?;
        Ok(ListSort {
            key: SortKey {
                column: (),
                descending,
                null_order,
            },
            op,
            null_option: direction.is_none() || placement.is_none(),
        })
    }
}

impl ListSort {
    pub(crate) fn output_type(&self, input: Type) -> Type {
        if self.op == ListOrder::Grade {
            Type::BigInt.list()
        } else {
            input
        }
    }

    pub(crate) fn apply(&self, value: &mut Value) -> Result<()> {
        if self.null_option {
            *value = Value::Null;
        } else if let Value::List(list) = value {
            let ty = list.ty.child()?;
            if self.op == ListOrder::Grade {
                let values = &list.values;
                let mut indices: Vec<_> = (0..values.len()).collect();
                indices.sort_by(|&i, &j| self.key.compare_as(&values[i], &values[j], ty));
                *value = Value::List(Arc::new(crate::List {
                    ty: self.output_type(list.ty),
                    values: indices
                        .into_iter()
                        .map(|i| Value::BigInt(i as i64 + 1))
                        .collect(),
                }));
                return Ok(());
            }
            Arc::make_mut(list)
                .values
                .sort_by(|a, b| self.key.compare_as(a, b, ty));
        }
        Ok(())
    }

    pub(crate) fn sql(&self, arg: &str) -> String {
        let name = match self.op {
            ListOrder::Sort => "list_sort",
            ListOrder::Reverse => "list_reverse_sort",
            ListOrder::Grade => "list_grade_up",
        };
        if self.null_option {
            return format!("{name}({arg}, NULL)");
        }
        let mut args = arg.to_string();
        if self.op != ListOrder::Reverse {
            args.push_str(if self.key.descending {
                ", 'DESC'"
            } else {
                ", 'ASC'"
            });
        }
        if let NullPlacement::Explicit(first) = self.key.null_order {
            args.push_str(if first {
                ", 'NULLS FIRST'"
            } else {
                ", 'NULLS LAST'"
            });
        }
        format!("{name}({args})")
    }
}
