//! Claims files and the reasons file (format 1). See `docs/knowledge-base.md`.
//!
//! A claims file holds claims (statements from a survey, an outside source,
//! the owner, ...) and checks attached to existing facts. The reasons file
//! says why unreached code is not reached. Every invalid record stops the
//! build with an error naming the file, the id and the reason.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::corrections::address::parse_address;
use crate::corrections::facts::is_valid_fact_id;

use super::checks::{Check, CheckContext};
use super::condition::INPUT_VAR;

pub const CLAIMS_FORMAT: u64 = 1;
pub const REASONS_FORMAT: u64 = 1;

/// Claim origins.
pub const ORIGINS: [&str; 4] = ["survey", "external", "owner", "other"];
/// Reason bases.
pub const BASES: [&str; 3] = ["shown", "waiver", "inferred"];
/// Reason target kinds.
pub const REASON_KINDS: [&str; 2] = ["block", "routine"];

/// A check with its JSON as written.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedCheck {
    pub check: Check,
    pub source: Value,
}

/// A claims-file claim.
#[derive(Debug, Clone, PartialEq)]
pub struct FileClaim {
    pub id: String,
    pub origin: String,
    pub source: Option<String>,
    pub topic: Option<String>,
    pub text: String,
    pub about: Vec<String>,
    pub check: Option<ParsedCheck>,
    pub depends_on: Vec<String>,
    /// The claims file it came from.
    pub file: String,
}

/// A check attached to an existing fact.
#[derive(Debug, Clone, PartialEq)]
pub struct FactCheck {
    pub fact: String,
    pub check: ParsedCheck,
    pub depends_on: Vec<String>,
    pub file: String,
}

/// Every claims file of a build, merged.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClaimSet {
    /// By id.
    pub claims: BTreeMap<String, FileClaim>,
    /// By fact id.
    pub checks: BTreeMap<String, FactCheck>,
}

/// A validation error: file, record id (when known), JSON path and reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimsError {
    pub file: String,
    pub id: Option<String>,
    pub path: String,
    pub reason: String,
}

impl std::fmt::Display for ClaimsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.id {
            Some(id) => write!(f, "{}: {id}: {}: {}", self.file, self.path, self.reason),
            None => write!(f, "{}: {}: {}", self.file, self.path, self.reason),
        }
    }
}

impl std::error::Error for ClaimsError {}

/// What claim validation needs to know about the current facts.
pub struct ClaimsContext<'a> {
    pub check: CheckContext<'a>,
    /// True when the id names a current (non-retracted) fact.
    pub is_fact: &'a dyn Fn(&str) -> bool,
}

/// A reason for code that is not reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason {
    pub target: u64,
    /// `block` or `routine`.
    pub kind: String,
    /// `shown`, `waiver` or `inferred`.
    pub basis: String,
    pub reason: String,
    pub by: Option<String>,
    pub evidence: Option<String>,
}

fn format_ok(v: &Value, expected: u64) -> bool {
    v.get("format").and_then(Value::as_u64) == Some(expected)
}

fn opt_str(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(format!("`{key}` must be a non-empty string")),
    }
}

fn depends_on(
    obj: &serde_json::Map<String, Value>,
    path: &str,
    ctx: &ClaimsContext,
) -> Result<Vec<String>, (String, String)> {
    let Some(v) = obj.get("depends_on") else {
        return Ok(vec![]);
    };
    let items = v
        .as_array()
        .ok_or_else(|| (format!("{path}.depends_on"), "expected a list".to_string()))?;
    let mut out = BTreeSet::new();
    for (i, x) in items.iter().enumerate() {
        let p = format!("{path}.depends_on[{i}]");
        let id = x
            .as_str()
            .ok_or_else(|| (p.clone(), "expected a variable id".to_string()))?;
        if id != INPUT_VAR && !(ctx.check.is_variable)(id) {
            return Err((p, format!("`{id}` is not a variable fact")));
        }
        out.insert(id.to_string());
    }
    Ok(out.into_iter().collect())
}

fn parse_check(
    obj: &serde_json::Map<String, Value>,
    path: &str,
    ctx: &ClaimsContext,
) -> Result<Option<ParsedCheck>, (String, String)> {
    match obj.get("check") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Check::parse(v, &format!("{path}.check"), &ctx.check)
            .map(|check| {
                Some(ParsedCheck {
                    check,
                    source: v.clone(),
                })
            })
            .map_err(|e| (e.path, e.reason)),
    }
}

impl ClaimSet {
    /// Parse one claims file and merge it in. Ids must be unique across files.
    pub fn add_file(
        &mut self,
        bytes: &[u8],
        file: &str,
        ctx: &ClaimsContext,
    ) -> Result<(), ClaimsError> {
        let fail = |id: Option<&str>, path: &str, reason: String| ClaimsError {
            file: file.to_string(),
            id: id.map(str::to_string),
            path: path.to_string(),
            reason,
        };
        let v: Value = serde_json::from_slice(bytes)
            .map_err(|e| fail(None, "$", format!("not valid JSON: {e}")))?;
        if !v.is_object() {
            return Err(fail(None, "$", "expected an object".into()));
        }
        if !format_ok(&v, CLAIMS_FORMAT) {
            return Err(fail(None, "$.format", format!("expected {CLAIMS_FORMAT}")));
        }
        let list = |key: &str| -> Result<Vec<Value>, ClaimsError> {
            match v.get(key) {
                None => Ok(vec![]),
                Some(Value::Array(a)) => Ok(a.clone()),
                Some(_) => Err(fail(None, &format!("$.{key}"), "expected a list".into())),
            }
        };
        for (i, c) in list("claims")?.iter().enumerate() {
            let path = format!("$.claims[{i}]");
            let obj = c
                .as_object()
                .ok_or_else(|| fail(None, &path, "expected an object".into()))?;
            let id = obj
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| fail(None, &format!("{path}.id"), "missing id".into()))?;
            let bad = |p: &str, reason: String| fail(Some(id), p, reason);
            if !is_valid_fact_id(id) {
                return Err(bad(
                    &format!("{path}.id"),
                    "must match [a-z0-9][a-z0-9._-]{0,95}".into(),
                ));
            }
            if (ctx.is_fact)(id) {
                return Err(bad(&format!("{path}.id"), "equals a fact id".into()));
            }
            if let Some(prev) = self.claims.get(id) {
                return Err(bad(
                    &format!("{path}.id"),
                    format!("duplicate claim id (also in {})", prev.file),
                ));
            }
            let origin = obj
                .get("origin")
                .and_then(Value::as_str)
                .filter(|o| ORIGINS.contains(o))
                .ok_or_else(|| {
                    bad(
                        &format!("{path}.origin"),
                        format!("expected one of {}", ORIGINS.join(", ")),
                    )
                })?;
            let source = opt_str(obj, "source").map_err(|r| bad(&format!("{path}.source"), r))?;
            if origin == "external" && source.is_none() {
                return Err(bad(
                    &format!("{path}.source"),
                    "required for an external claim".into(),
                ));
            }
            let topic = opt_str(obj, "topic").map_err(|r| bad(&format!("{path}.topic"), r))?;
            let text = obj
                .get("text")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty() && t.chars().count() <= 300)
                .ok_or_else(|| {
                    bad(
                        &format!("{path}.text"),
                        "expected 1 to 300 characters".into(),
                    )
                })?;
            let about = match obj.get("about") {
                None => vec![],
                Some(Value::Array(a)) => a
                    .iter()
                    .enumerate()
                    .map(|(j, x)| {
                        x.as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .ok_or_else(|| {
                                bad(
                                    &format!("{path}.about[{j}]"),
                                    "expected an address, fact id or entity name".into(),
                                )
                            })
                    })
                    .collect::<Result<_, _>>()?,
                Some(_) => return Err(bad(&format!("{path}.about"), "expected a list".into())),
            };
            let check = parse_check(obj, &path, ctx).map_err(|(p, r)| bad(&p, r))?;
            let depends_on = depends_on(obj, &path, ctx).map_err(|(p, r)| bad(&p, r))?;
            self.claims.insert(
                id.to_string(),
                FileClaim {
                    id: id.to_string(),
                    origin: origin.to_string(),
                    source,
                    topic,
                    text: text.to_string(),
                    about,
                    check,
                    depends_on,
                    file: file.to_string(),
                },
            );
        }
        for (i, c) in list("checks")?.iter().enumerate() {
            let path = format!("$.checks[{i}]");
            let obj = c
                .as_object()
                .ok_or_else(|| fail(None, &path, "expected an object".into()))?;
            let fact = obj
                .get("fact")
                .and_then(Value::as_str)
                .ok_or_else(|| fail(None, &format!("{path}.fact"), "missing fact id".into()))?;
            let bad = |p: &str, reason: String| fail(Some(fact), p, reason);
            if !(ctx.is_fact)(fact) {
                return Err(bad(
                    &format!("{path}.fact"),
                    "no such fact (or it is retracted)".into(),
                ));
            }
            if let Some(prev) = self.checks.get(fact) {
                return Err(bad(
                    &format!("{path}.fact"),
                    format!("the fact already has a check (in {})", prev.file),
                ));
            }
            let check = parse_check(obj, &path, ctx)
                .map_err(|(p, r)| bad(&p, r))?
                .ok_or_else(|| bad(&format!("{path}.check"), "missing check".into()))?;
            let depends_on = depends_on(obj, &path, ctx).map_err(|(p, r)| bad(&p, r))?;
            self.checks.insert(
                fact.to_string(),
                FactCheck {
                    fact: fact.to_string(),
                    check,
                    depends_on,
                    file: file.to_string(),
                },
            );
        }
        Ok(())
    }

    /// A canonical, order-independent text of the set, for the input digest.
    pub fn digest_text(&self) -> String {
        let mut out = String::new();
        for c in self.claims.values() {
            out.push_str(&format!(
                "claim\0{}\0{}\0{:?}\0{:?}\0{}\0{:?}\0{}\0{:?}\0{}\n",
                c.id,
                c.origin,
                c.source,
                c.topic,
                c.text,
                c.about,
                c.check
                    .as_ref()
                    .map(|k| k.source.to_string())
                    .unwrap_or_default(),
                c.depends_on,
                c.file
            ));
        }
        for c in self.checks.values() {
            out.push_str(&format!(
                "check\0{}\0{}\0{:?}\0{}\n",
                c.fact, c.check.source, c.depends_on, c.file
            ));
        }
        out
    }
}

/// Parse the reasons file.
pub fn parse_reasons(bytes: &[u8], file: &str) -> Result<Vec<Reason>, ClaimsError> {
    let fail = |id: Option<&str>, path: &str, reason: String| ClaimsError {
        file: file.to_string(),
        id: id.map(str::to_string),
        path: path.to_string(),
        reason,
    };
    let v: Value = serde_json::from_slice(bytes)
        .map_err(|e| fail(None, "$", format!("not valid JSON: {e}")))?;
    if !v.is_object() {
        return Err(fail(None, "$", "expected an object".into()));
    }
    if !format_ok(&v, REASONS_FORMAT) {
        return Err(fail(None, "$.format", format!("expected {REASONS_FORMAT}")));
    }
    let items = match v.get("reasons") {
        None => return Ok(vec![]),
        Some(Value::Array(a)) => a,
        Some(_) => return Err(fail(None, "$.reasons", "expected a list".into())),
    };
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for (i, r) in items.iter().enumerate() {
        let path = format!("$.reasons[{i}]");
        let obj = r
            .as_object()
            .ok_or_else(|| fail(None, &path, "expected an object".into()))?;
        let target_text = obj.get("target").and_then(Value::as_str).ok_or_else(|| {
            fail(
                None,
                &format!("{path}.target"),
                "expected an address".into(),
            )
        })?;
        let bad = |p: &str, reason: String| fail(Some(target_text), p, reason);
        let target = parse_address(target_text)
            .ok_or_else(|| bad(&format!("{path}.target"), "expected a `0x` address".into()))?;
        let field = |key: &str, allowed: &[&str]| -> Result<String, ClaimsError> {
            obj.get(key)
                .and_then(Value::as_str)
                .filter(|x| allowed.contains(x))
                .map(str::to_string)
                .ok_or_else(|| {
                    bad(
                        &format!("{path}.{key}"),
                        format!("expected one of {}", allowed.join(", ")),
                    )
                })
        };
        let kind = field("kind", &REASON_KINDS)?;
        let basis = field("basis", &BASES)?;
        let reason = obj
            .get("reason")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| bad(&format!("{path}.reason"), "expected text".into()))?
            .to_string();
        let by = opt_str(obj, "by").map_err(|e| bad(&format!("{path}.by"), e))?;
        let evidence = opt_str(obj, "evidence").map_err(|e| bad(&format!("{path}.evidence"), e))?;
        if basis == "waiver" && by.is_none() {
            return Err(bad(
                &format!("{path}.by"),
                "a waiver must name its owner in `by`".into(),
            ));
        }
        if basis == "shown" && evidence.is_none() {
            return Err(bad(
                &format!("{path}.evidence"),
                "a shown reason must cite its `evidence`".into(),
            ));
        }
        if !seen.insert((kind.clone(), target)) {
            return Err(bad(
                &format!("{path}.target"),
                format!("a second {kind} reason for this target"),
            ));
        }
        out.push(Reason {
            target,
            kind,
            basis,
            reason,
            by,
            evidence,
        });
    }
    out.sort_by(|a, b| (a.target, &a.kind).cmp(&(b.target, &b.kind)));
    Ok(out)
}
