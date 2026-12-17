//! The condition grammar shared by named states (and later, claims).
//!
//! Composites: `{"all":[c...]}`, `{"any":[c...]}`, `{"not":c}`.
//! Leaves: `{"var": ID, OP: V}` with `OP` one of `eq ne lt le gt ge`
//! (integer), `in` (list), `bits_set` / `bits_clear` (integer mask), and
//! `{"var":"input","held":"b"}` for one button. Claims may also use
//! `{"state": NAME}`, which holds when the run state satisfies the named
//! state's condition; [`Condition::expand_states`] replaces it before evaluation.

use std::collections::BTreeSet;

use serde_json::Value;

/// The pseudo-variable holding the buttons held during a frame.
pub const INPUT_VAR: &str = "input";

/// Buttons of the `input` mask, bit i for `BUTTONS[i]`.
pub const BUTTONS: [&str; 8] = ["up", "down", "left", "right", "a", "b", "c", "start"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    All(Vec<Condition>),
    Any(Vec<Condition>),
    Not(Box<Condition>),
    Leaf {
        var: String,
        test: Test,
    },
    /// `{"state": NAME}`: a named state (claims only; expanded before use).
    State(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Test {
    Eq(i64),
    Ne(i64),
    Lt(i64),
    Le(i64),
    Gt(i64),
    Ge(i64),
    In(Vec<i64>),
    BitsSet(i64),
    BitsClear(i64),
    /// Bit index of a button in the `input` mask.
    Held(u8),
}

/// A parse error: the JSON path (relative to the condition, `$` = its root)
/// and the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionError {
    pub path: String,
    pub reason: String,
}

impl std::fmt::Display for ConditionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.reason)
    }
}

impl std::error::Error for ConditionError {}

const OPS: [&str; 10] = [
    "eq",
    "ne",
    "lt",
    "le",
    "gt",
    "ge",
    "in",
    "bits_set",
    "bits_clear",
    "held",
];

fn err(path: &str, reason: impl Into<String>) -> ConditionError {
    ConditionError {
        path: path.to_string(),
        reason: reason.into(),
    }
}

/// An integer: a JSON integer or a `0x` hex string.
fn integer(v: &Value, path: &str) -> Result<i64, ConditionError> {
    if let Some(i) = v.as_i64() {
        return Ok(i);
    }
    if let Some(s) = v.as_str()
        && let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))
        && let Ok(i) = i64::from_str_radix(h, 16)
    {
        return Ok(i);
    }
    Err(err(path, "expected an integer"))
}

impl Condition {
    /// Parse a condition. Error paths start at `$`.
    pub fn parse(value: &Value) -> Result<Condition, ConditionError> {
        Self::parse_at(value, "$")
    }

    /// Parse a condition whose JSON path is `path` (for error messages).
    pub fn parse_at(value: &Value, path: &str) -> Result<Condition, ConditionError> {
        let obj = value
            .as_object()
            .ok_or_else(|| err(path, "a condition must be an object"))?;
        for key in ["all", "any"] {
            if let Some(v) = obj.get(key) {
                if obj.len() != 1 {
                    return Err(err(path, format!("`{key}` must be the only key")));
                }
                let items = v
                    .as_array()
                    .ok_or_else(|| err(&format!("{path}.{key}"), "expected a list"))?;
                if items.is_empty() {
                    return Err(err(&format!("{path}.{key}"), "must not be empty"));
                }
                let parsed = items
                    .iter()
                    .enumerate()
                    .map(|(i, c)| Self::parse_at(c, &format!("{path}.{key}[{i}]")))
                    .collect::<Result<Vec<_>, _>>()?;
                return Ok(if key == "all" {
                    Condition::All(parsed)
                } else {
                    Condition::Any(parsed)
                });
            }
        }
        if let Some(v) = obj.get("not") {
            if obj.len() != 1 {
                return Err(err(path, "`not` must be the only key"));
            }
            return Ok(Condition::Not(Box::new(Self::parse_at(
                v,
                &format!("{path}.not"),
            )?)));
        }
        if let Some(v) = obj.get("state") {
            if obj.len() != 1 {
                return Err(err(path, "`state` must be the only key"));
            }
            return match v.as_str().filter(|s| !s.is_empty()) {
                Some(name) => Ok(Condition::State(name.to_string())),
                None => Err(err(&format!("{path}.state"), "expected a state name")),
            };
        }
        let var = match obj.get("var") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(_) => return Err(err(&format!("{path}.var"), "expected a variable id")),
            None => {
                return Err(err(
                    path,
                    "expected `all`, `any`, `not`, a `var` leaf or a `state` leaf",
                ));
            }
        };
        let mut ops = obj.keys().filter(|k| k.as_str() != "var");
        let op = match (ops.next(), ops.next()) {
            (Some(op), None) => op.clone(),
            (None, _) => return Err(err(path, "a leaf needs one operator")),
            (Some(_), Some(_)) => return Err(err(path, "a leaf takes exactly one operator")),
        };
        let op_path = format!("{path}.{op}");
        let v = &obj[&op];
        let test = match op.as_str() {
            "eq" => Test::Eq(integer(v, &op_path)?),
            "ne" => Test::Ne(integer(v, &op_path)?),
            "lt" => Test::Lt(integer(v, &op_path)?),
            "le" => Test::Le(integer(v, &op_path)?),
            "gt" => Test::Gt(integer(v, &op_path)?),
            "ge" => Test::Ge(integer(v, &op_path)?),
            "bits_set" => Test::BitsSet(integer(v, &op_path)?),
            "bits_clear" => Test::BitsClear(integer(v, &op_path)?),
            "in" => {
                let items = v
                    .as_array()
                    .ok_or_else(|| err(&op_path, "expected a list of integers"))?;
                Test::In(
                    items
                        .iter()
                        .enumerate()
                        .map(|(i, x)| integer(x, &format!("{op_path}[{i}]")))
                        .collect::<Result<_, _>>()?,
                )
            }
            "held" => {
                if var != INPUT_VAR {
                    return Err(err(&op_path, "`held` applies only to `input`"));
                }
                let name = v
                    .as_str()
                    .ok_or_else(|| err(&op_path, "expected a button name"))?;
                let bit = BUTTONS.iter().position(|b| *b == name).ok_or_else(|| {
                    err(
                        &op_path,
                        format!(
                            "unknown button `{name}` (expected one of {})",
                            BUTTONS.join(" ")
                        ),
                    )
                })?;
                Test::Held(bit as u8)
            }
            other => {
                return Err(err(
                    &op_path,
                    format!(
                        "unknown operator `{other}` (expected one of {})",
                        OPS.join(" ")
                    ),
                ));
            }
        };
        Ok(Condition::Leaf { var, test })
    }

    /// Every variable id the condition reads, sorted.
    pub fn variables(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        self.collect_vars(&mut out);
        out
    }

    fn collect_vars(&self, out: &mut BTreeSet<String>) {
        match self {
            Condition::All(cs) | Condition::Any(cs) => cs.iter().for_each(|c| c.collect_vars(out)),
            Condition::Not(c) => c.collect_vars(out),
            Condition::Leaf { var, .. } => {
                out.insert(var.clone());
            }
            Condition::State(_) => {}
        }
    }

    /// Named states the condition refers to through `{"state": NAME}` leaves.
    pub fn state_names(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        self.collect_states(&mut out);
        out
    }

    fn collect_states(&self, out: &mut BTreeSet<String>) {
        match self {
            Condition::All(cs) | Condition::Any(cs) => {
                cs.iter().for_each(|c| c.collect_states(out))
            }
            Condition::Not(c) => c.collect_states(out),
            Condition::Leaf { .. } => {}
            Condition::State(name) => {
                out.insert(name.clone());
            }
        }
    }

    /// Replace every `{"state": NAME}` leaf with that named state's condition.
    /// `lookup` returns `None` for an unknown name, which is an error.
    pub fn expand_states(
        &self,
        lookup: &dyn Fn(&str) -> Option<Condition>,
    ) -> Result<Condition, String> {
        Ok(match self {
            Condition::All(cs) => Condition::All(
                cs.iter()
                    .map(|c| c.expand_states(lookup))
                    .collect::<Result<_, _>>()?,
            ),
            Condition::Any(cs) => Condition::Any(
                cs.iter()
                    .map(|c| c.expand_states(lookup))
                    .collect::<Result<_, _>>()?,
            ),
            Condition::Not(c) => Condition::Not(Box::new(c.expand_states(lookup)?)),
            Condition::Leaf { .. } => self.clone(),
            Condition::State(name) => {
                lookup(name).ok_or_else(|| format!("unknown named state `{name}`"))?
            }
        })
    }

    /// Variable ids with their JSON path inside the condition (`$` = root).
    pub fn variable_paths(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        self.collect_paths("$", &mut out);
        out
    }

    fn collect_paths(&self, path: &str, out: &mut Vec<(String, String)>) {
        match self {
            Condition::All(cs) => cs
                .iter()
                .enumerate()
                .for_each(|(i, c)| c.collect_paths(&format!("{path}.all[{i}]"), out)),
            Condition::Any(cs) => cs
                .iter()
                .enumerate()
                .for_each(|(i, c)| c.collect_paths(&format!("{path}.any[{i}]"), out)),
            Condition::Not(c) => c.collect_paths(&format!("{path}.not"), out),
            Condition::Leaf { var, .. } => out.push((var.clone(), format!("{path}.var"))),
            Condition::State(_) => {}
        }
    }

    /// Evaluate with `value_of(var)`. `None` when a variable has no value
    /// (or a `state` leaf was not expanded).
    pub fn eval(&self, value_of: &dyn Fn(&str) -> Option<i64>) -> Option<bool> {
        Some(match self {
            Condition::All(cs) => {
                let mut all = true;
                for c in cs {
                    all &= c.eval(value_of)?;
                }
                all
            }
            Condition::Any(cs) => {
                let mut any = false;
                for c in cs {
                    any |= c.eval(value_of)?;
                }
                any
            }
            Condition::Not(c) => !c.eval(value_of)?,
            Condition::State(_) => return None,
            Condition::Leaf { var, test } => {
                let v = value_of(var)?;
                match test {
                    Test::Eq(x) => v == *x,
                    Test::Ne(x) => v != *x,
                    Test::Lt(x) => v < *x,
                    Test::Le(x) => v <= *x,
                    Test::Gt(x) => v > *x,
                    Test::Ge(x) => v >= *x,
                    Test::In(xs) => xs.contains(&v),
                    Test::BitsSet(m) => v & m == *m,
                    Test::BitsClear(m) => v & m == 0,
                    Test::Held(bit) => v & (1 << bit) != 0,
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_and_evaluates() {
        let c = Condition::parse(&json!({"all": [
            {"var": "var.flow", "eq": 4},
            {"not": {"var": "var.dead", "in": [1, 2]}},
            {"var": "input", "held": "b"}
        ]}))
        .unwrap();
        let vals = |v: &str| match v {
            "var.flow" => Some(4),
            "var.dead" => Some(0),
            "input" => Some(0b10_0000),
            _ => None,
        };
        assert_eq!(c.eval(&vals), Some(true));
        assert_eq!(c.eval(&|_| None), None);
        assert_eq!(c.variables().len(), 3);
    }

    #[test]
    fn errors_name_the_path() {
        let e = Condition::parse(&json!({"any": [{"var": "x", "eq": 1}, {"var": "x", "zz": 1}]}))
            .unwrap_err();
        assert_eq!(e.path, "$.any[1].zz");
        let e = Condition::parse(&json!({"var": "x", "held": "b"})).unwrap_err();
        assert!(e.reason.contains("input"));
    }
}
