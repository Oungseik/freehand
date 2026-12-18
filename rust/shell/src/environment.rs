use crate::ShellError;
use glob::Pattern;
use serde_json::Value;
use std::{collections::BTreeMap, ffi::OsString};

const CORE: &[&str] = &[
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TERM",
    "TMPDIR",
    "USER",
    "TZ",
    "FREEHAND_HOME",
    "FREEHAND_SESSION",
];

fn patterns(value: &Value) -> Result<Vec<Pattern>, ShellError> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|s| {
            Pattern::new(&s.to_uppercase()).map_err(|err| {
                ShellError::Invalid(format!(
                    "bash: invalid shell_environment_policy pattern {s}: {err}"
                ))
            })
        })
        .collect()
}

pub(super) fn filter(
    env: impl IntoIterator<Item = (OsString, OsString)>,
    policy: Option<&Value>,
) -> Result<BTreeMap<OsString, OsString>, ShellError> {
    let policy = policy.unwrap_or(&Value::Null);
    let inherit = policy["inherit"]
        .as_str()
        .unwrap_or("all")
        .to_ascii_lowercase();
    let omit_secrets = policy["ignore_default_excludes"] == false;
    let exclude = patterns(&policy["exclude"])?;
    let only = patterns(&policy["include_only"])?;
    let mut filtered = BTreeMap::new();
    for (key, val) in env {
        let name = key.to_string_lossy();
        if inherit == "none" || (inherit == "core" && !CORE.contains(&name.as_ref())) {
            continue;
        }
        let upper = name.to_uppercase();
        if omit_secrets && ["KEY", "SECRET", "TOKEN"].iter().any(|s| upper.contains(s))
            || exclude.iter().any(|p| p.matches(&upper))
            || (!only.is_empty() && !only.iter().any(|p| p.matches(&upper)))
        {
            continue;
        }
        filtered.insert(key, val);
    }
    if let Some(set) = policy["set"].as_object() {
        for (name, value) in set {
            let value = match value {
                Value::Null => continue,
                Value::String(s) => s.clone(),
                Value::Bool(b) => if *b { "True" } else { "False" }.into(),
                value => value.to_string(),
            };
            filtered.insert(name.into(), value.into());
        }
    }
    Ok(filtered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ordering_matches_shell_policy() {
        let env = || {
            ["HOME", "PATH", "API_KEY", "Other_Token", "NORMAL_VAR"]
                .map(|k| (k.into(), "val".into()))
        };
        let names = |policy: Value| {
            filter(env(), Some(&policy))
                .unwrap()
                .into_keys()
                .map(|s| s.into_string().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(filter(env(), None).unwrap().len(), 5);
        assert_eq!(
            names(json!({"ignore_default_excludes":false})),
            ["HOME", "NORMAL_VAR", "PATH"]
        );
        assert_eq!(
            names(json!({"inherit":"core","exclude":["ho?e"],"set":{"extra":1}})),
            ["PATH", "extra"]
        );
        assert_eq!(names(json!({"include_only":["normal_*"]})), ["NORMAL_VAR"]);
        assert!(names(json!({"inherit":"none"})).is_empty());
    }
}
