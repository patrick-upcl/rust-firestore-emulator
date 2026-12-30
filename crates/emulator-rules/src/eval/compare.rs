//! Equality, order, membership and type tests.
//!
//! Every function here has to fail, not answer `false`, when a query leaves the answer open:
//! `!` would turn a wrong `false` into access.

use std::cmp::Ordering;

use super::{Error, Evaluator, Result, fail};
use crate::{Value, value::Undetermined};

fn undetermined<T>() -> Result<T> {
    fail("The query does not determine this value.")
}

/// Type name, with one name for both kinds of number, or `None` when not known.
fn type_class(value: &Value) -> Option<&'static str> {
    match value {
        Value::Int(_) | Value::Float(_) => Some("number"),
        Value::Undetermined(u) if !u.contains.is_empty() => Some("list"),
        Value::Undetermined(u) => {
            // A range filter only finds values of its own type.
            let (bound, _) = u.lower.as_ref().or(u.upper.as_ref())?;
            type_class(bound)
        }
        other => Some(other.type_name()),
    }
}

pub(super) fn is_type(value: &Value, name: &str) -> Result<bool> {
    match value {
        Value::Undetermined(_) => match (type_class(value), name) {
            (None, _) | (Some("number"), "int" | "float") => undetermined(),
            (Some(class), name) => Ok(class == name),
        },
        value => Ok(value.type_name() == name || type_class(value) == Some(name)),
    }
}

/// `Ok(None)` when one side is NaN.
fn order(a: &Value, b: &Value) -> Result<Option<Ordering>> {
    Ok(match (a, b) {
        (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
        (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
        (Value::Int(a), Value::Float(b)) => (*a as f64).partial_cmp(b),
        (Value::Float(a), Value::Int(b)) => a.partial_cmp(&(*b as f64)),
        (Value::String(a), Value::String(b)) => Some(a.cmp(b)),
        (Value::Timestamp(a), Value::Timestamp(b)) => Some(a.cmp(b)),
        (Value::Duration(a), Value::Duration(b)) => Some(a.cmp(b)),
        (a, b) => {
            return fail(format!(
                "Cannot compare a {} with a {}.",
                a.type_name(),
                b.type_name()
            ));
        }
    })
}

/// Collects partial answers: one `false` decides, otherwise one failure makes it a failure.
fn all(results: impl Iterator<Item = Result<bool>>) -> Result<bool> {
    let mut failure = None;
    for result in results {
        match result {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(err @ Error::Failed(..)) => failure = Some(err),
            Err(stop) => return Err(stop),
        }
    }
    failure.map_or(Ok(true), Err)
}

impl Undetermined {
    fn equal(&self, other: &Value) -> Result<bool> {
        if self.lower.is_none() && self.upper.is_none() {
            return undetermined();
        }
        let below = match &self.lower {
            Some((bound, inclusive)) => match order(other, bound)? {
                Some(Ordering::Less) => return Ok(false),
                Some(Ordering::Equal) if !inclusive => return Ok(false),
                Some(Ordering::Equal) => true,
                Some(Ordering::Greater) => false,
                None => return Ok(false),
            },
            None => false,
        };
        let above = match &self.upper {
            Some((bound, inclusive)) => match order(other, bound)? {
                Some(Ordering::Greater) => return Ok(false),
                Some(Ordering::Equal) if !inclusive => return Ok(false),
                Some(Ordering::Equal) => true,
                Some(Ordering::Less) => false,
                None => return Ok(false),
            },
            None => false,
        };
        if below && above {
            Ok(true)
        } else {
            undetermined()
        }
    }

    /// `self < other`, or `self <= other` when `or_equal`.
    fn less(&self, other: &Value, or_equal: bool) -> Result<bool> {
        if let Some((bound, inclusive)) = &self.upper {
            match order(bound, other)? {
                Some(Ordering::Less) => return Ok(true),
                Some(Ordering::Equal) if or_equal || !inclusive => return Ok(true),
                None => return Ok(false),
                _ => {}
            }
        }
        if let Some((bound, inclusive)) = &self.lower {
            match order(bound, other)? {
                Some(Ordering::Greater) => return Ok(false),
                Some(Ordering::Equal) if !or_equal || !inclusive => return Ok(false),
                None => return Ok(false),
                _ => {}
            }
        }
        undetermined()
    }
}

impl Evaluator<'_> {
    pub(super) fn less(&mut self, left: &Value, right: &Value, or_equal: bool) -> Result<bool> {
        self.charge(1)?;
        match (left, right) {
            (Value::Undetermined(_), Value::Undetermined(_)) => undetermined(),
            (Value::Undetermined(left), right) => left.less(right, or_equal),
            // left < right is not (right <= left), as neither side is NaN here.
            (Value::Float(left), Value::Undetermined(_)) if left.is_nan() => Ok(false),
            (left, Value::Undetermined(right)) => right.less(left, !or_equal).map(|v| !v),
            (left, right) => Ok(match order(left, right)? {
                Some(Ordering::Less) => true,
                Some(Ordering::Equal) => or_equal,
                Some(Ordering::Greater) | None => false,
            }),
        }
    }

    pub(super) fn equal(&mut self, a: &Value, b: &Value) -> Result<bool> {
        self.charge(5)?;
        Ok(match (a, b) {
            (Value::Undetermined(known), other) | (other, Value::Undetermined(known)) => {
                return match (type_class(a), type_class(b)) {
                    (Some(a), Some(b)) if a != b => Ok(false),
                    _ if matches!((a, b), (Value::Undetermined(_), Value::Undetermined(_))) => {
                        undetermined()
                    }
                    _ => known.equal(other),
                };
            }
            (Value::Null, Value::Null) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Int(_) | Value::Float(_), Value::Int(_) | Value::Float(_)) => {
                order(a, b)? == Some(Ordering::Equal)
            }
            (Value::String(a), Value::String(b)) => {
                self.charge(a.len().min(b.len()) / 16)?;
                a == b
            }
            (Value::Bytes(a), Value::Bytes(b)) => {
                self.charge(a.len().min(b.len()) / 16)?;
                a == b
            }
            (Value::Timestamp(a), Value::Timestamp(b)) => a == b,
            (Value::Duration(a), Value::Duration(b)) => a == b,
            (
                Value::LatLng {
                    latitude: a_lat,
                    longitude: a_lng,
                },
                Value::LatLng {
                    latitude: b_lat,
                    longitude: b_lng,
                },
            ) => a_lat == b_lat && a_lng == b_lng,
            (Value::Path(a), Value::Path(b)) => {
                self.charge(a.segments.len().min(b.segments.len()))?;
                a.segments == b.segments
            }
            (Value::List(a), Value::List(b)) => {
                return if a.len() == b.len() {
                    all(a.iter().zip(&**b).map(|(a, b)| self.equal(a, b)))
                } else {
                    Ok(false)
                };
            }
            (Value::Map(a), Value::Map(b)) => {
                if a.open || b.open {
                    return undetermined();
                }
                if a.entries.len() != b.entries.len() {
                    return Ok(false);
                }
                return all(a.entries.iter().zip(&*b.entries).map(
                    |((a_key, a_value), (b_key, b_value))| {
                        Ok(a_key == b_key && self.equal(a_value, b_value)?)
                    },
                ));
            }
            (Value::Set(a), Value::Set(b)) => {
                return if a.0.len() == b.0.len() {
                    self.contains_all(&a.0, &b.0)
                } else {
                    Ok(false)
                };
            }
            (Value::MapDiff(_), Value::MapDiff(_)) => return fail("Cannot compare map diffs."),
            _ => false,
        })
    }

    pub(super) fn contains(&mut self, items: &[Value], wanted: &Value) -> Result<bool> {
        let mut failure = None;
        for item in items {
            match self.equal(item, wanted) {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(err @ Error::Failed(..)) => failure = Some(err),
                Err(stop) => return Err(stop),
            }
        }
        failure.map_or(Ok(false), Err)
    }

    pub(super) fn contains_all(&mut self, items: &[Value], wanted: &[Value]) -> Result<bool> {
        all(wanted.iter().map(|wanted| self.contains(items, wanted)))
    }

    pub(super) fn contains_any(&mut self, items: &[Value], wanted: &[Value]) -> Result<bool> {
        let mut failure = None;
        for wanted in wanted {
            match self.contains(items, wanted) {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(err @ Error::Failed(..)) => failure = Some(err),
                Err(stop) => return Err(stop),
            }
        }
        failure.map_or(Ok(false), Err)
    }

    pub(super) fn is_in(&mut self, wanted: &Value, container: &Value) -> Result<bool> {
        match (container, wanted) {
            (Value::List(items), wanted) => self.contains(items, wanted),
            (Value::Set(items), wanted) => self.contains(&items.0, wanted),
            (Value::Map(map), Value::String(key)) => match map.entries.get(key) {
                // A filter only finds documents that have the field.
                Some(_) => Ok(true),
                None if map.open => undetermined(),
                None => Ok(false),
            },
            (Value::Undetermined(list), wanted) => {
                if self.contains(&list.contains, wanted)? {
                    Ok(true)
                } else {
                    undetermined()
                }
            }
            (container, wanted) => fail(format!(
                "Cannot test for a {} in a {}.",
                wanted.type_name(),
                container.type_name()
            )),
        }
    }
}
