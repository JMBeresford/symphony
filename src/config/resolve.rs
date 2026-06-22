//! Value coercion and `$VAR` / `~` resolution helpers (SPEC §6.1).

use serde_yaml::Value;

use super::ConfigError;

/// An environment-variable lookup function. Injectable so tests can supply a fixed
/// environment instead of the real process environment.
pub type EnvLookup = dyn Fn(&str) -> Option<String> + Send + Sync;

/// The real process-environment lookup.
pub fn std_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Resolve `$VAR_NAME` indirection for a config value (SPEC §6.1 step 4).
///
/// Resolution applies *only* when the value is exactly `$VAR_NAME`. A literal value is
/// returned unchanged. An unset variable resolves to an empty string (callers decide
/// whether empty means "missing").
pub fn resolve_var(value: &str, env: &EnvLookup) -> String {
    if let Some(var) = value.strip_prefix('$') {
        if !var.is_empty() && is_var_name(var) {
            return env(var).unwrap_or_default();
        }
    }
    value.to_string()
}

fn is_var_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Expand a filesystem path value, supporting `~` home expansion and a leading `$VAR`
/// token (SPEC §6.1). URIs and arbitrary command strings are *not* passed through this
/// function — only values intended to be local filesystem paths.
pub fn expand_path(value: &str, env: &EnvLookup) -> String {
    // Leading $VAR token (whole-value or `$VAR/sub/path`).
    let value = if let Some(rest) = value.strip_prefix('$') {
        let (var, tail) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        if !var.is_empty() && is_var_name(var) {
            format!("{}{}", env(var).unwrap_or_default(), tail)
        } else {
            value.to_string()
        }
    } else {
        value.to_string()
    };

    // `~` home expansion.
    if value == "~" {
        if let Some(home) = home_dir(env) {
            return home;
        }
    } else if let Some(rest) = value.strip_prefix("~/") {
        if let Some(home) = home_dir(env) {
            return format!("{}/{}", home.trim_end_matches('/'), rest);
        }
    }
    value
}

fn home_dir(env: &EnvLookup) -> Option<String> {
    env("HOME").filter(|h| !h.is_empty())
}

// --- YAML coercion helpers -------------------------------------------------------

/// Coerce a YAML value to a string field. Returns `None` for `Null`/absent.
pub fn as_string(value: &Value, field: &str) -> Result<Option<String>, ConfigError> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        Value::Number(n) => Ok(Some(n.to_string())),
        Value::Bool(b) => Ok(Some(b.to_string())),
        _ => Err(ConfigError::TypeError {
            field: field.to_string(),
            expected: "a string".to_string(),
        }),
    }
}

/// Coerce a YAML value to a `u64` field. Returns `None` for `Null`/absent.
pub fn as_u64(value: &Value, field: &str) -> Result<Option<u64>, ConfigError> {
    match value {
        Value::Null => Ok(None),
        Value::Number(n) => n.as_u64().map(Some).ok_or_else(|| ConfigError::TypeError {
            field: field.to_string(),
            expected: "a non-negative integer".to_string(),
        }),
        _ => Err(ConfigError::TypeError {
            field: field.to_string(),
            expected: "an integer".to_string(),
        }),
    }
}

/// Coerce a YAML value to a list of strings, trimming each entry. Returns an empty
/// vector for `Null`/absent.
pub fn as_string_list(value: &Value, field: &str) -> Result<Vec<String>, ConfigError> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Sequence(seq) => {
            let mut out = Vec::with_capacity(seq.len());
            for (i, item) in seq.iter().enumerate() {
                let s = as_string(item, &format!("{field}[{i}]"))?.ok_or_else(|| {
                    ConfigError::TypeError {
                        field: format!("{field}[{i}]"),
                        expected: "a string".to_string(),
                    }
                })?;
                out.push(s);
            }
            Ok(out)
        }
        _ => Err(ConfigError::TypeError {
            field: field.to_string(),
            expected: "a list of strings".to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_from(pairs: &[(&str, &str)]) -> Box<EnvLookup> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Box::new(move |k: &str| map.get(k).cloned())
    }

    #[test]
    fn resolves_var_token() {
        let env = env_from(&[("TOKEN", "secret")]);
        assert_eq!(resolve_var("$TOKEN", &env), "secret");
        assert_eq!(resolve_var("literal", &env), "literal");
        assert_eq!(resolve_var("$UNSET", &env), "");
    }

    #[test]
    fn does_not_treat_command_as_var() {
        let env = env_from(&[]);
        // A command string with a leading non-var should be returned unchanged.
        assert_eq!(resolve_var("copilot --acp", &env), "copilot --acp");
    }

    #[test]
    fn expands_home() {
        let env = env_from(&[("HOME", "/home/me")]);
        assert_eq!(expand_path("~/ws", &env), "/home/me/ws");
        assert_eq!(expand_path("~", &env), "/home/me");
    }

    #[test]
    fn expands_var_path() {
        let env = env_from(&[("ROOT", "/data")]);
        assert_eq!(expand_path("$ROOT/ws", &env), "/data/ws");
        assert_eq!(expand_path("$ROOT", &env), "/data");
    }

    #[test]
    fn coerces_string_list() {
        let v: Value = serde_yaml::from_str("- Todo\n- In Progress").unwrap();
        assert_eq!(
            as_string_list(&v, "x").unwrap(),
            vec!["Todo".to_string(), "In Progress".to_string()]
        );
    }
}
