//! Operators, built-in functions and methods.
//! <https://firebase.google.com/docs/reference/rules/rules>

use std::{collections::BTreeSet, sync::Arc};

use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use regex::Regex;
use time::{Date, Duration, Month, OffsetDateTime, Time};

use super::{Error, Evaluator, Result, fail};
use crate::{
    Value,
    parser::BinaryOp,
    re2,
    value::{Map, MapDiff, Set},
};

const NANOS_PER_SECOND: i128 = 1_000_000_000;
/// <https://firebase.google.com/docs/reference/rules/rules.Duration#seconds>
const MAX_DURATION_SECONDS: i128 = 315_576_000_000;
const EARTH_RADIUS_METERS: f64 = 6_371_010.0;
/// What a list element costs in `Evaluator::charge`, next to one byte of text.
const ELEMENT: usize = 16;

pub(super) fn field(target: &Value, name: &str) -> Result<Value> {
    match target {
        Value::Map(map) => match map.entries.get(name) {
            Some(value) => Ok(value.clone()),
            None if map.open => fail(format!("The query does not determine '{name}'.")),
            None => fail(format!("Property '{name}' is undefined.")),
        },
        Value::Path(path) => match path.names.get(name) {
            Some(index) => Ok(Value::String(path.segments[*index].clone())),
            None => fail(format!("The path has no binding '{name}'.")),
        },
        other => fail(format!("A {} has no property '{name}'.", other.type_name())),
    }
}

fn integer(value: Option<i64>) -> Result<Value> {
    value
        .map(Value::Int)
        .ok_or_else(|| Error::Failed(None, "Integer overflow or division by zero.".to_owned()))
}

/// Converts a float without fraction.
fn float_to_int(value: f64) -> Result<Value> {
    // Both limits are exact powers of two; the upper one is the first value out of range.
    if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&value) {
        Ok(Value::Int(value as i64))
    } else {
        fail("The number does not fit an integer.")
    }
}

fn to_float(value: &Value) -> Option<f64> {
    match value {
        Value::Int(v) => Some(*v as f64),
        Value::Float(v) => Some(*v),
        _ => None,
    }
}

fn duration(nanos: i128) -> Result<Value> {
    let seconds = nanos / NANOS_PER_SECOND;
    if seconds.abs() > MAX_DURATION_SECONDS {
        return fail("The duration is out of range.");
    }
    Ok(Value::Duration(Duration::new(
        seconds as i64,
        (nanos % NANOS_PER_SECOND) as i32,
    )))
}

fn timestamp(nanos: i128) -> Result<Value> {
    match OffsetDateTime::from_unix_timestamp_nanos(nanos) {
        Ok(time) if (1..=9999).contains(&time.year()) => Ok(Value::Timestamp(time)),
        _ => fail("The timestamp is out of range."),
    }
}

/// The text of a value that `string()` accepts.
fn to_text(value: &Value) -> Option<Arc<str>> {
    Some(match value {
        Value::Null => "null".into(),
        Value::Bool(v) => v.to_string().into(),
        Value::Int(v) => v.to_string().into(),
        Value::Float(v) => format!("{v:?}").into(),
        Value::String(v) => v.clone(),
        _ => return None,
    })
}

fn wrong_arguments<T>(name: &str, args: &[&Value]) -> Result<T> {
    let types: Vec<_> = args.iter().map(|arg| arg.type_name()).collect();
    fail(format!("'{name}' does not accept ({}).", types.join(", ")))
}

fn slice_bounds(start: i64, end: i64, length: usize) -> Result<(usize, usize)> {
    match (usize::try_from(start), usize::try_from(end)) {
        (Ok(start), Ok(end)) if start <= end && end <= length => Ok((start, end)),
        _ => fail("The range is out of bounds."),
    }
}

impl Evaluator<'_> {
    pub(super) fn arithmetic(&mut self, op: BinaryOp, a: &Value, b: &Value) -> Result<Value> {
        use BinaryOp::{Add, Divide, Multiply, Remainder, Subtract};
        match (a, op, b) {
            (Value::Int(a), op, Value::Int(b)) => integer(match op {
                Add => a.checked_add(*b),
                Subtract => a.checked_sub(*b),
                Multiply => a.checked_mul(*b),
                Divide => a.checked_div(*b),
                Remainder => a.checked_rem(*b),
                _ => None,
            }),
            (Value::String(a), Add, Value::String(b)) => {
                self.charge(a.len() + b.len())?;
                Ok(Value::from(format!("{a}{b}")))
            }
            (Value::Timestamp(a), Add, Value::Duration(b))
            | (Value::Duration(b), Add, Value::Timestamp(a)) => {
                timestamp(a.unix_timestamp_nanos() + b.whole_nanoseconds())
            }
            (Value::Timestamp(a), Subtract, Value::Duration(b)) => {
                timestamp(a.unix_timestamp_nanos() - b.whole_nanoseconds())
            }
            (Value::Timestamp(a), Subtract, Value::Timestamp(b)) => {
                duration(a.unix_timestamp_nanos() - b.unix_timestamp_nanos())
            }
            (Value::Duration(a), Add, Value::Duration(b)) => {
                duration(a.whole_nanoseconds() + b.whole_nanoseconds())
            }
            (Value::Duration(a), Subtract, Value::Duration(b)) => {
                duration(a.whole_nanoseconds() - b.whole_nanoseconds())
            }
            (a, op, b) => match (to_float(a), op, to_float(b)) {
                (Some(a), Add, Some(b)) => Ok(Value::Float(a + b)),
                (Some(a), Subtract, Some(b)) => Ok(Value::Float(a - b)),
                (Some(a), Multiply, Some(b)) => Ok(Value::Float(a * b)),
                (Some(a), Divide, Some(b)) => Ok(Value::Float(a / b)),
                (Some(a), Remainder, Some(b)) => Ok(Value::Float(a % b)),
                _ => fail(format!(
                    "Cannot calculate with a {} and a {}.",
                    a.type_name(),
                    b.type_name()
                )),
            },
        }
    }

    pub(super) fn index(&mut self, target: &Value, index: &Value) -> Result<Value> {
        let out_of_bounds = || Error::Failed(None, "The index is out of bounds.".to_owned());
        match (target, index) {
            (Value::Map(_) | Value::Path(_), Value::String(name)) => field(target, name),
            (Value::List(items), Value::Int(i)) => usize::try_from(*i)
                .ok()
                .and_then(|i| items.get(i).cloned())
                .ok_or_else(out_of_bounds),
            (Value::Path(path), Value::Int(i)) => usize::try_from(*i)
                .ok()
                .and_then(|i| path.segments.get(i).cloned())
                .map(Value::String)
                .ok_or_else(out_of_bounds),
            (Value::String(text), Value::Int(i)) => {
                self.charge(text.len())?;
                usize::try_from(*i)
                    .ok()
                    .and_then(|i| text.chars().nth(i))
                    .map(|c| Value::from(c.to_string()))
                    .ok_or_else(out_of_bounds)
            }
            (target, index) => fail(format!(
                "Cannot use a {} as index of a {}.",
                index.type_name(),
                target.type_name()
            )),
        }
    }

    pub(super) fn range(&mut self, values: &[Value]) -> Result<Value> {
        match values {
            [Value::List(items), Value::Int(start), Value::Int(end)] => {
                let (start, end) = slice_bounds(*start, *end, items.len())?;
                self.charge((end - start) * ELEMENT)?;
                Ok(Value::List(items[start..end].into()))
            }
            [Value::String(text), Value::Int(start), Value::Int(end)] => {
                self.charge(text.len())?;
                let (start, end) = slice_bounds(*start, *end, text.chars().count())?;
                let part: String = text.chars().skip(start).take(end - start).collect();
                Ok(part.into())
            }
            values => wrong_arguments("[:]", &values.iter().collect::<Vec<_>>()),
        }
    }

    #[inline(never)]
    pub(super) fn builtin(&mut self, name: &'static str, args: &[Value]) -> Result<Value> {
        match (name, args) {
            ("get" | "firestore.get", [path]) => self.lookup(path, false),
            ("getAfter", [path]) => self.lookup(path, true),
            ("exists" | "firestore.exists", [path]) => self
                .lookup(path, false)
                .map(|found| Value::Bool(!matches!(found, Value::Null))),
            ("existsAfter", [path]) => self
                .lookup(path, true)
                .map(|found| Value::Bool(!matches!(found, Value::Null))),
            ("debug", [value]) => {
                tracing::debug!(?value, "rules debug()");
                Ok(value.clone())
            }
            ("path", [Value::String(text)]) => {
                self.charge(text.len() * ELEMENT)?;
                let segments: Vec<&str> =
                    text.strip_prefix('/').unwrap_or(text).split('/').collect();
                if segments.contains(&"") {
                    return fail("A path cannot have empty segments.");
                }
                Ok(Value::Path(crate::Path::new(segments)))
            }
            ("string", [value]) => match to_text(value) {
                Some(text) => Ok(Value::String(text)),
                None => wrong_arguments(name, &[value]),
            },
            ("bool", [value @ Value::Bool(_)])
            | ("int", [value @ Value::Int(_)])
            | ("float", [value @ Value::Float(_)]) => Ok(value.clone()),
            ("bool", [Value::String(text)]) => match &**text {
                "true" => Ok(Value::Bool(true)),
                "false" => Ok(Value::Bool(false)),
                _ => fail("The string is not a bool."),
            },
            ("int", [Value::Float(value)]) => float_to_int(value.trunc()),
            ("int", [Value::String(text)]) => match text.parse() {
                Ok(value) => Ok(Value::Int(value)),
                Err(_) => fail("The string is not an integer."),
            },
            ("float", [Value::Int(value)]) => Ok(Value::Float(*value as f64)),
            ("float", [Value::String(text)]) => match text.parse() {
                // Rust also reads "inf" and "nan".
                Ok(value) if text.ends_with(|c: char| c.is_ascii_digit() || c == '.') => {
                    Ok(Value::Float(value))
                }
                _ => fail("The string is not a number."),
            },
            ("latlng.value", [latitude, longitude]) => {
                match (to_float(latitude), to_float(longitude)) {
                    (Some(latitude), Some(longitude))
                        if latitude.abs() <= 90.0 && longitude.abs() <= 180.0 =>
                    {
                        Ok(Value::LatLng {
                            latitude,
                            longitude,
                        })
                    }
                    _ => fail("Invalid coordinates."),
                }
            }
            (name, args) if name.starts_with("math.") => math(name, args),
            (name, args) => time_function(name, args),
        }
    }

    #[inline(never)]
    pub(super) fn method(
        &mut self,
        receiver: &Value,
        name: &'static str,
        args: &[Value],
        regex: Option<&Regex>,
    ) -> Result<Value> {
        match (receiver, name, args) {
            (Value::String(text), _, _) => self.string_method(text, name, args, regex),
            (Value::List(items), _, _) => self.list_method(items, name, args),
            (Value::Set(set), _, _) => self.set_method(&set.0, name, args),
            (Value::Map(map), _, _) => self.map_method(map, name, args),
            (Value::MapDiff(diff), _, []) => self.diff_method(diff, name),
            (Value::Timestamp(time), _, []) => timestamp_method(time, name),
            (Value::Duration(value), "seconds", []) => Ok(Value::Int(value.whole_seconds())),
            (Value::Duration(value), "nanos", []) => {
                Ok(Value::Int(value.subsec_nanoseconds().into()))
            }
            (Value::Bytes(bytes), "size", []) => Ok(Value::Int(bytes.len() as i64)),
            (Value::Bytes(bytes), "toBase64", []) => {
                self.charge(bytes.len() * 2)?;
                Ok(URL_SAFE.encode(bytes).into())
            }
            (Value::Bytes(bytes), "toHexString", []) => {
                self.charge(bytes.len() * 2)?;
                let digit = |v: u8| char::from(b"0123456789ABCDEF"[usize::from(v)]);
                let hex: String = bytes
                    .iter()
                    .flat_map(|b| [digit(b >> 4), digit(b & 15)])
                    .collect();
                Ok(hex.into())
            }
            (Value::LatLng { latitude, .. }, "latitude", []) => Ok(Value::Float(*latitude)),
            (Value::LatLng { longitude, .. }, "longitude", []) => Ok(Value::Float(*longitude)),
            (
                Value::LatLng {
                    latitude,
                    longitude,
                },
                "distance",
                [
                    Value::LatLng {
                        latitude: other_latitude,
                        longitude: other_longitude,
                    },
                ],
            ) => Ok(Value::Float(distance(
                (*latitude, *longitude),
                (*other_latitude, *other_longitude),
            ))),
            // `array-contains` proves the presence of some elements.
            (Value::Undetermined(list), "hasAny" | "hasAll", [Value::List(wanted)]) => {
                let proven = if name == "hasAny" {
                    self.contains_any(&list.contains, wanted)?
                } else {
                    !list.contains.is_empty() && self.contains_all(&list.contains, wanted)?
                };
                if proven {
                    Ok(Value::Bool(true))
                } else {
                    fail("The query does not determine this list.")
                }
            }
            (receiver, name, args) => no_method(receiver, name, args),
        }
    }

    fn string_method(
        &mut self,
        text: &Arc<str>,
        name: &'static str,
        args: &[Value],
        regex: Option<&Regex>,
    ) -> Result<Value> {
        self.charge(text.len())?;
        Ok(match (name, args) {
            ("size", []) => Value::Int(text.chars().count() as i64),
            ("lower", []) => text.to_lowercase().into(),
            ("upper", []) => text.to_uppercase().into(),
            ("trim", []) => text.trim().into(),
            ("toUtf8", []) => Value::Bytes(text.as_bytes().into()),
            ("matches" | "split", [Value::String(pattern)])
            | ("replace", [Value::String(pattern), Value::String(_)]) => {
                let dynamic;
                let regex = match regex {
                    Some(regex) => regex,
                    None => {
                        // Compiling costs far more than reading.
                        self.charge(pattern.len().saturating_mul(1000))?;
                        dynamic = re2::compile(pattern, name == "matches")
                            .map_err(|err| Error::Failed(None, err))?;
                        &dynamic
                    }
                };
                match (name, args) {
                    ("matches", _) => Value::Bool(regex.is_match(text)),
                    ("replace", [_, Value::String(substitute)]) => {
                        self.replace(text, regex, substitute)?
                    }
                    _ => {
                        if regex.is_match("") {
                            return fail("split() needs a pattern that matches some text.");
                        }
                        self.charge(text.len() * ELEMENT)?;
                        Value::list(regex.split(text).map(Value::from))
                    }
                }
            }
            _ => return no_method(&Value::String(text.clone()), name, args),
        })
    }

    fn replace(&mut self, text: &str, regex: &Regex, substitute: &str) -> Result<Value> {
        let mut out = String::new();
        let mut copied = 0;
        for found in regex.find_iter(text) {
            // Charged one by one, before the text grows.
            self.charge(substitute.len() + 1)?;
            out.push_str(&text[copied..found.start()]);
            out.push_str(substitute);
            copied = found.end();
        }
        out.push_str(&text[copied..]);
        Ok(out.into())
    }

    fn list_method(&mut self, items: &Arc<[Value]>, name: &str, args: &[Value]) -> Result<Value> {
        self.charge(items.len())?;
        Ok(match (name, args) {
            ("size", []) => Value::Int(items.len() as i64),
            ("hasAll", [Value::List(other)]) => Value::Bool(self.contains_all(items, other)?),
            ("hasAny", [Value::List(other)]) => Value::Bool(self.contains_any(items, other)?),
            ("hasOnly", [Value::List(other)]) => Value::Bool(self.contains_all(other, items)?),
            ("concat", [Value::List(other)]) => {
                self.charge((items.len() + other.len()) * ELEMENT)?;
                Value::list(items.iter().chain(&**other).cloned())
            }
            ("removeAll", [Value::List(other)]) => {
                Value::List(self.filter(items, other, false)?.into())
            }
            ("toSet", []) => self.set(items.iter().cloned())?,
            ("join", [Value::String(separator)]) => {
                let mut out = String::new();
                for (i, item) in items.iter().enumerate() {
                    let Some(text) = to_text(item) else {
                        return fail(format!("Cannot join a {}.", item.type_name()));
                    };
                    self.charge(text.len() + separator.len())?;
                    if i > 0 {
                        out.push_str(separator);
                    }
                    out.push_str(&text);
                }
                out.into()
            }
            _ => return no_method(&Value::List(items.clone()), name, args),
        })
    }

    fn set_method(&mut self, items: &Arc<[Value]>, name: &str, args: &[Value]) -> Result<Value> {
        self.charge(items.len())?;
        Ok(match (name, args) {
            ("size", []) => Value::Int(items.len() as i64),
            ("hasAll", [Value::List(other) | Value::Set(Set(other))]) => {
                Value::Bool(self.contains_all(items, other)?)
            }
            ("hasAny", [Value::List(other) | Value::Set(Set(other))]) => {
                Value::Bool(self.contains_any(items, other)?)
            }
            ("hasOnly", [Value::List(other) | Value::Set(Set(other))]) => {
                Value::Bool(self.contains_all(other, items)?)
            }
            ("union", [Value::Set(other)]) => self.set(items.iter().chain(&*other.0).cloned())?,
            ("intersection", [Value::Set(other)]) => {
                Value::Set(Set(self.filter(items, &other.0, true)?.into()))
            }
            ("difference", [Value::Set(other)]) => {
                Value::Set(Set(self.filter(items, &other.0, false)?.into()))
            }
            _ => return no_method(&Value::Set(Set(items.clone())), name, args),
        })
    }

    /// The items whose presence in `other` equals `keep`.
    fn filter(&mut self, items: &[Value], other: &[Value], keep: bool) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for item in items {
            if self.contains(other, item)? == keep {
                self.charge(ELEMENT)?;
                out.push(item.clone());
            }
        }
        Ok(out)
    }

    /// Keeps the first of equal elements.
    fn set(&mut self, items: impl Iterator<Item = Value>) -> Result<Value> {
        let mut out: Vec<Value> = Vec::new();
        for item in items {
            if !self.contains(&out, &item)? {
                self.charge(ELEMENT)?;
                out.push(item);
            }
        }
        Ok(Value::Set(Set(out.into())))
    }

    fn map_method(&mut self, map: &Map, name: &str, args: &[Value]) -> Result<Value> {
        self.charge(map.entries.len() * ELEMENT)?;
        Ok(match (name, args) {
            ("get", [Value::String(key), default]) => self.map_get(map, &[key], default)?,
            ("get", [Value::List(keys), default]) if !keys.is_empty() => {
                let mut path = Vec::new();
                for key in &**keys {
                    let Value::String(key) = key else {
                        return no_method(&Value::Map(map.clone()), name, args);
                    };
                    path.push(key);
                }
                self.map_get(map, &path, default)?
            }
            _ if map.open => return fail("The query does not determine all fields."),
            ("size", []) => Value::Int(map.entries.len() as i64),
            ("keys", []) => Value::list(map.entries.keys().cloned().map(Value::String)),
            ("values", []) => Value::list(map.entries.values().cloned()),
            ("diff", [Value::Map(old)]) if !old.open => Value::MapDiff(MapDiff {
                new: map.clone(),
                old: old.clone(),
            }),
            _ => return no_method(&Value::Map(map.clone()), name, args),
        })
    }

    fn map_get(&mut self, map: &Map, keys: &[&Arc<str>], default: &Value) -> Result<Value> {
        let mut map = map.clone();
        for (i, key) in keys.iter().enumerate() {
            match map.entries.get(*key) {
                None if map.open => return fail(format!("The query does not determine '{key}'.")),
                None => return Ok(default.clone()),
                Some(value) if i + 1 == keys.len() => return Ok(value.clone()),
                Some(Value::Map(inner)) => map = inner.clone(),
                Some(Value::Undetermined(_)) => {
                    return fail(format!("The query does not determine '{key}'."));
                }
                Some(_) => return Ok(default.clone()),
            }
        }
        Ok(default.clone())
    }

    fn diff_method(&mut self, diff: &MapDiff, name: &str) -> Result<Value> {
        let (new, old) = (&diff.new.entries, &diff.old.entries);
        self.charge((new.len() + old.len()) * ELEMENT)?;
        let mut keys = BTreeSet::new();
        if matches!(name, "addedKeys" | "affectedKeys") {
            keys.extend(new.keys().filter(|key| !old.contains_key(*key)));
        }
        if matches!(name, "removedKeys" | "affectedKeys") {
            keys.extend(old.keys().filter(|key| !new.contains_key(*key)));
        }
        if matches!(name, "changedKeys" | "unchangedKeys" | "affectedKeys") {
            for (key, value) in &**new {
                if let Some(old_value) = old.get(key)
                    && self.equal(value, old_value)? == (name == "unchangedKeys")
                {
                    keys.insert(key);
                }
            }
        }
        if !name.ends_with("Keys") {
            return no_method(&Value::MapDiff(diff.clone()), name, &[]);
        }
        let keys = keys.into_iter().cloned().map(Value::String).collect();
        Ok(Value::Set(Set(keys)))
    }
}

fn no_method<T>(receiver: &Value, name: &str, args: &[Value]) -> Result<T> {
    let types: Vec<_> = args.iter().map(Value::type_name).collect();
    fail(format!(
        "A {} has no method {name}({}).",
        receiver.type_name(),
        types.join(", ")
    ))
}

fn math(name: &str, args: &[Value]) -> Result<Value> {
    let numbers: Option<Vec<f64>> = args.iter().map(to_float).collect();
    match (name, args, numbers.as_deref()) {
        ("math.abs", [Value::Int(v)], _) => integer(v.checked_abs()),
        ("math.ceil" | "math.floor" | "math.round", [Value::Int(v)], _) => Ok(Value::Int(*v)),
        ("math.abs", _, Some([v])) => Ok(Value::Float(v.abs())),
        ("math.ceil", _, Some([v])) => float_to_int(v.ceil()),
        ("math.floor", _, Some([v])) => float_to_int(v.floor()),
        ("math.round", _, Some([v])) => float_to_int(v.round()),
        ("math.isInfinite", _, Some([v])) => Ok(Value::Bool(v.is_infinite())),
        ("math.isNaN", _, Some([v])) => Ok(Value::Bool(v.is_nan())),
        ("math.sqrt", _, Some([v])) => Ok(Value::Float(v.sqrt())),
        ("math.pow", _, Some([base, exponent])) => Ok(Value::Float(base.powf(*exponent))),
        _ => wrong_arguments(name, &args.iter().collect::<Vec<_>>()),
    }
}

/// `duration.*` and `timestamp.*`.
fn time_function(name: &str, args: &[Value]) -> Result<Value> {
    match (name, args) {
        ("duration.abs", [Value::Duration(value)]) => duration(value.whole_nanoseconds().abs()),
        ("duration.value", [Value::Int(magnitude), Value::String(unit)]) => {
            let nanos = match &**unit {
                "w" => 7 * 86_400 * NANOS_PER_SECOND,
                "d" => 86_400 * NANOS_PER_SECOND,
                "h" => 3_600 * NANOS_PER_SECOND,
                "m" => 60 * NANOS_PER_SECOND,
                "s" => NANOS_PER_SECOND,
                "ms" => 1_000_000,
                "ns" => 1,
                _ => return fail(format!("Unknown duration unit '{unit}'.")),
            };
            // An i64 times nanoseconds per week fits an i128.
            duration(i128::from(*magnitude) * nanos)
        }
        (
            "duration.time",
            [
                Value::Int(hours),
                Value::Int(minutes),
                Value::Int(seconds),
                Value::Int(nanos),
            ],
        ) => duration(
            (i128::from(*hours) * 3_600 + i128::from(*minutes) * 60 + i128::from(*seconds))
                * NANOS_PER_SECOND
                + i128::from(*nanos),
        ),
        ("timestamp.value", [Value::Int(millis)]) => timestamp(i128::from(*millis) * 1_000_000),
        ("timestamp.date", [Value::Int(year), Value::Int(month), Value::Int(day)]) => {
            let month = u8::try_from(*month)
                .ok()
                .and_then(|m| Month::try_from(m).ok());
            let date = match (i32::try_from(*year), month, u8::try_from(*day)) {
                (Ok(year @ 1..=9999), Some(month), Ok(day)) => {
                    Date::from_calendar_date(year, month, day).ok()
                }
                _ => None,
            };
            match date {
                Some(date) => Ok(Value::Timestamp(date.midnight().assume_utc())),
                None => fail("Invalid date."),
            }
        }
        _ => wrong_arguments(name, &args.iter().collect::<Vec<_>>()),
    }
}

fn timestamp_method(value: &OffsetDateTime, name: &str) -> Result<Value> {
    let value = value.to_offset(time::UtcOffset::UTC);
    Ok(Value::Int(match name {
        "date" => return Ok(Value::Timestamp(value.replace_time(Time::MIDNIGHT))),
        "time" => return Ok(Value::Duration(value.time() - Time::MIDNIGHT)),
        "year" => value.year().into(),
        "month" => u8::from(value.month()).into(),
        "day" => value.day().into(),
        "dayOfWeek" => value.weekday().number_from_monday().into(),
        "dayOfYear" => value.ordinal().into(),
        "hours" => value.hour().into(),
        "minutes" => value.minute().into(),
        "seconds" => value.second().into(),
        "nanos" => value.nanosecond().into(),
        "toMillis" => value.unix_timestamp_nanos().div_euclid(1_000_000) as i64,
        _ => return no_method(&Value::Timestamp(value), name, &[]),
    }))
}

/// Great-circle distance in meters (haversine).
fn distance((lat_a, lng_a): (f64, f64), (lat_b, lng_b): (f64, f64)) -> f64 {
    let (lat_a, lat_b) = (lat_a.to_radians(), lat_b.to_radians());
    let half_lat = ((lat_b - lat_a) / 2.0).sin();
    let half_lng = ((lng_b - lng_a).to_radians() / 2.0).sin();
    let h = half_lat.powi(2) + lat_a.cos() * lat_b.cos() * half_lng.powi(2);
    2.0 * EARTH_RADIUS_METERS * h.min(1.0).sqrt().asin()
}
