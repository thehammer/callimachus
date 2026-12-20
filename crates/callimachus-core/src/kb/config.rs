//! The knowledge-base config file (format 1).

use std::collections::BTreeSet;

use serde_json::Value;

use super::condition::{Condition, INPUT_VAR};

pub const CONFIG_FORMAT: u64 = 1;

/// Reserved state name: "observed in any state".
pub const ANY_STATE: &str = "any";

#[derive(Debug, Clone, PartialEq)]
pub struct NamedState {
    pub name: String,
    pub when: Condition,
    /// The condition as written, for display.
    pub source: Value,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct KbConfig {
    pub player_facing_topics: Vec<String>,
    /// Variable fact ids whose reads and writes never make a routine
    /// player-facing (widely shared state, such as a global timer).
    pub player_facing_exempt: Vec<String>,
    pub states: Vec<NamedState>,
    /// Fact address spaces that lie in the program image (default `["rom"]`).
    pub program_spaces: Vec<String>,
    /// Claims files, relative to the config file.
    pub claims: Vec<String>,
    /// The reasons file, relative to the config file.
    pub reasons: Option<String>,
}

impl KbConfig {
    /// The named state called `name`.
    pub fn state(&self, name: &str) -> Option<&NamedState> {
        self.states.iter().find(|s| s.name == name)
    }
}

/// A validation error: config file, JSON path and reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub file: String,
    pub path: String,
    pub reason: String,
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}: {}", self.file, self.path, self.reason)
    }
}

impl std::error::Error for ConfigError {}

impl KbConfig {
    /// Parse and validate config bytes. `file` names the file in errors;
    /// `is_variable(id)` says whether a fact id names a `variable` fact.
    /// Unknown top-level keys are ignored (later formats add some).
    pub fn parse(
        bytes: &[u8],
        file: &str,
        is_variable: &dyn Fn(&str) -> bool,
    ) -> Result<KbConfig, ConfigError> {
        let fail = |path: &str, reason: String| ConfigError {
            file: file.to_string(),
            path: path.to_string(),
            reason,
        };
        let v: Value =
            serde_json::from_slice(bytes).map_err(|e| fail("$", format!("not valid JSON: {e}")))?;
        let obj = v
            .as_object()
            .ok_or_else(|| fail("$", "expected an object".into()))?;
        match obj.get("format").and_then(Value::as_u64) {
            Some(CONFIG_FORMAT) => {}
            _ => {
                return Err(fail("$.format", format!("expected {CONFIG_FORMAT}")));
            }
        }
        let strings = |key: &str| -> Result<Vec<String>, ConfigError> {
            match obj.get(key) {
                None => Ok(vec![]),
                Some(Value::Array(items)) => items
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        t.as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .ok_or_else(|| {
                                fail(&format!("$.{key}[{i}]"), "expected a string".into())
                            })
                    })
                    .collect(),
                Some(_) => Err(fail(
                    &format!("$.{key}"),
                    "expected a list of strings".into(),
                )),
            }
        };
        let player_facing_topics = strings("player_facing_topics")?;
        let player_facing_exempt = strings("player_facing_exempt")?;
        for (i, id) in player_facing_exempt.iter().enumerate() {
            if !is_variable(id) {
                return Err(fail(
                    &format!("$.player_facing_exempt[{i}]"),
                    format!(
                        "`{id}` is not a variable fact (unknown id, or a fact of another kind)"
                    ),
                ));
            }
        }
        let claims = strings("claims")?;
        let reasons = match obj.get("reasons") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(_) => return Err(fail("$.reasons", "expected a file name".into())),
        };
        let mut program_spaces = strings("program_spaces")?;
        if !obj.contains_key("program_spaces") {
            program_spaces = vec!["rom".to_string()];
        }

        let mut states = Vec::new();
        let mut names = BTreeSet::new();
        match obj.get("states") {
            None => {}
            Some(Value::Array(items)) => {
                for (i, s) in items.iter().enumerate() {
                    let at = format!("$.states[{i}]");
                    let name = s
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|n| !n.is_empty())
                        .ok_or_else(|| fail(&format!("{at}.name"), "expected a name".into()))?;
                    if name == ANY_STATE {
                        return Err(fail(
                            &format!("{at}.name"),
                            format!("`{ANY_STATE}` is reserved"),
                        ));
                    }
                    if !names.insert(name.to_string()) {
                        return Err(fail(
                            &format!("{at}.name"),
                            format!("duplicate state name `{name}`"),
                        ));
                    }
                    let when_at = format!("{at}.when");
                    let source = s
                        .get("when")
                        .ok_or_else(|| fail(&when_at, "missing condition".into()))?;
                    let when = Condition::parse_at(source, &when_at)
                        .map_err(|e| fail(&e.path, e.reason))?;
                    if !when.state_names().is_empty() {
                        return Err(fail(
                            &when_at,
                            "a named state cannot refer to another named state".into(),
                        ));
                    }
                    for (var, path) in when.variable_paths() {
                        if var != INPUT_VAR && !is_variable(&var) {
                            let path = format!("{when_at}{}", &path[1..]);
                            return Err(fail(&path, format!("`{var}` is not a variable fact")));
                        }
                    }
                    states.push(NamedState {
                        name: name.to_string(),
                        when,
                        source: source.clone(),
                    });
                }
            }
            Some(_) => return Err(fail("$.states", "expected a list".into())),
        }
        Ok(KbConfig {
            player_facing_topics,
            player_facing_exempt,
            states,
            program_spaces,
            claims,
            reasons,
        })
    }
}
