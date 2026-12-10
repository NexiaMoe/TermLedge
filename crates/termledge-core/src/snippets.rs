use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnippetVariable {
    pub name: String,
    pub default_value: Option<String>,
}

/// Scans `template` for `{{name}}` and `{{name:default}}` placeholders.
///
/// Trims whitespace around `name` and ignores empty names. Deduplicates by `name`
/// while preserving first-seen order; if an earlier occurrence had no default and
/// a later occurrence provides one, the default value is filled in.
pub fn extract_variables(template: &str) -> Vec<SnippetVariable> {
    let mut vars: Vec<SnippetVariable> = Vec::new();
    let mut index_by_name: HashMap<String, usize> = HashMap::new();

    for_each_placeholder(template, |_, _, name, default| {
        let default_opt = default.filter(|d| !d.is_empty()).map(str::to_string);
        if let Some(&idx) = index_by_name.get(name) {
            if vars[idx].default_value.is_none() && default_opt.is_some() {
                vars[idx].default_value = default_opt;
            }
        } else {
            let idx = vars.len();
            index_by_name.insert(name.to_string(), idx);
            vars.push(SnippetVariable {
                name: name.to_string(),
                default_value: default_opt,
            });
        }
    });

    vars
}

/// Renders `template` by replacing each `{{name}}` / `{{name:default}}` placeholder
/// with `values.get(name)` (when present and non-empty), falling back to `default` or `""`.
/// Unmatched braces and empty-name placeholders are left untouched.
pub fn render_snippet(template: &str, values: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut cursor = 0;

    for_each_placeholder(template, |start, end, name, default| {
        out.push_str(&template[cursor..start]);
        let replacement = values
            .get(name)
            .filter(|v| !v.is_empty())
            .map(String::as_str)
            .or(default)
            .unwrap_or("");
        out.push_str(replacement);
        cursor = end;
    });

    out.push_str(&template[cursor..]);
    out
}

/// Collapses `body` into a single-line preview suitable for UI list rows,
/// truncating to at most `max_chars` characters with a trailing `…` if needed.
pub fn snippet_preview(body: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let prefix: String = collapsed.chars().take(max_chars - 1).collect();
    let trimmed = prefix.trim_end();
    format!("{trimmed}…")
}

fn for_each_placeholder<'a, F>(template: &'a str, mut f: F)
where
    F: FnMut(usize, usize, &'a str, Option<&'a str>),
{
    let mut pos = 0;
    while let Some(open_rel) = template[pos..].find("{{") {
        let start = pos + open_rel;
        let content_start = start + 2;
        let Some(close_rel) = template[content_start..].find("}}") else {
            break;
        };
        let inner = &template[content_start..content_start + close_rel];
        if let Some(nested_open) = inner.find("{{") {
            pos = content_start + nested_open;
            continue;
        }
        let end = content_start + close_rel + 2;
        let (raw_name, default) = match inner.split_once(':') {
            Some((n, d)) => (n, Some(d)),
            None => (inner, None),
        };
        let name = raw_name.trim();
        if !name.is_empty() {
            f(start, end, name, default);
        }
        pos = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_variables_handles_multiple_duplicates_and_defaults() {
        let tpl = "ssh -p {{port:22}} {{ user }}@{{host}} 'tail -f {{log}} && echo {{host:prod.local}} {{port:2222}}'";
        let vars = extract_variables(tpl);
        assert_eq!(
            vars,
            vec![
                SnippetVariable {
                    name: "port".into(),
                    default_value: Some("22".into()),
                },
                SnippetVariable {
                    name: "user".into(),
                    default_value: None,
                },
                SnippetVariable {
                    name: "host".into(),
                    default_value: Some("prod.local".into()),
                },
                SnippetVariable {
                    name: "log".into(),
                    default_value: None,
                },
            ]
        );
    }

    #[test]
    fn extract_variables_ignores_empty_names_and_unmatched_braces() {
        assert!(extract_variables("").is_empty());
        assert!(extract_variables("echo hello world").is_empty());
        assert!(extract_variables("{{}} {{   }} {{:fallback}}").is_empty());
        assert!(extract_variables("echo {{unclosed").is_empty());
        assert!(extract_variables("echo stray}}").is_empty());

        let vars = extract_variables("echo {{unclosed then {{url:https://example.com:8443}}");
        assert_eq!(
            vars,
            vec![SnippetVariable {
                name: "url".into(),
                default_value: Some("https://example.com:8443".into()),
            }]
        );
    }

    #[test]
    fn render_snippet_applies_values_defaults_and_fallbacks() {
        let tpl = "kubectl -n {{ns:default}} logs {{pod}} --tail={{lines:100}} {{extra}}";
        let mut values = HashMap::new();
        values.insert("pod".into(), "api-0".into());
        values.insert("ns".into(), String::new()); // empty falls back to default
        values.insert("lines".into(), "50".into());

        let rendered = render_snippet(tpl, &values);
        assert_eq!(rendered, "kubectl -n default logs api-0 --tail=50 ");
    }

    #[test]
    fn render_snippet_preserves_empty_and_unmatched_braces() {
        let values = HashMap::from([("host".into(), "10.0.0.1".into())]);
        assert_eq!(render_snippet("", &values), "");
        assert_eq!(
            render_snippet("echo {{}} {{host}} {{unclosed", &values),
            "echo {{}} 10.0.0.1 {{unclosed"
        );
        assert_eq!(
            render_snippet("{{broken {{host:localhost}}", &HashMap::new()),
            "{{broken localhost"
        );
    }

    #[test]
    fn snippet_preview_collapses_and_truncates() {
        assert_eq!(snippet_preview("  ls  -la \n\t /var/log  ", 40), "ls -la /var/log");
        assert_eq!(snippet_preview("echo hello world", 10), "echo hell…");
        assert_eq!(snippet_preview("echo hello world", 16), "echo hello world");
        assert_eq!(snippet_preview("echo hello", 0), "");
        assert_eq!(snippet_preview("echo hello", 1), "…");
    }
}
