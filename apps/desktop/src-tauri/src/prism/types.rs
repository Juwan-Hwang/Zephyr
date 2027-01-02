//! Shared types, constants, and utility functions for the Prism module.

use serde::{Deserialize, Serialize};

use zephyr_core::config::sanitizer::{
    merged_mapping_get, sanitize_base_filename, url_decode_complete, RESERVED_DEVICE_NAMES,
};

/// Maximum allowed size for user-supplied text inputs (10 MB).
pub const MAX_INPUT_SIZE: usize = 10 * 1024 * 1024;

/// Maximum allowed size for identifier-like inputs (KV keys, group names,
/// override names). The 10 MB text limit is sized for whole scripts and
/// configs; identifiers stored on every write need a far smaller cap.
pub const MAX_NAME_SIZE: usize = 1024;
pub(super) const BUILTIN_POLICIES: &[&str] = &["DIRECT", "REJECT", "REJECT-DROP", "PASS"];

// ===========================================================================
// Serializable types
// ===========================================================================

#[derive(Serialize)]
pub struct RuleFileInfo {
    pub subscription_hours: Option<u64>,
    pub filename: String,
    pub rule_count: usize,
    pub source: String,
    /// `false` when the file is parked as `<name>.prism.yaml.disabled`
    /// (see `prism_toggle_group`); `filename` is still the base name.
    pub enabled: bool,
    /// Generated workspace file owned by an override, edited through that override only.
    pub read_only: bool,
    /// Ownership could not be resolved, so mutations remain unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_reason: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RuleGroup {
    pub name: String,
    pub files: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RuleGroups {
    pub groups: Vec<RuleGroup>,
}

#[derive(Serialize, Deserialize)]
pub struct PrismSettings {
    pub auto_apply: bool,
}

// ===========================================================================
// Utility functions
// ===========================================================================

/// Reject inputs that exceed `MAX_INPUT_SIZE`.
pub fn check_input_size(input: &str, label: &str) -> Result<(), String> {
    if input.len() > MAX_INPUT_SIZE {
        return Err(format!(
            "{label} too large ({} bytes, max {MAX_INPUT_SIZE} bytes)",
            input.len()
        ));
    }
    Ok(())
}

/// Reject identifier-like inputs that exceed `MAX_NAME_SIZE`.
pub fn check_name_size(input: &str, label: &str) -> Result<(), String> {
    if input.len() > MAX_NAME_SIZE {
        return Err(format!(
            "{label} too large ({} bytes, max {MAX_NAME_SIZE} bytes)",
            input.len()
        ));
    }
    Ok(())
}

/// Validate that an identifier (plugin ID, override ID, etc.) is safe and contains no path traversal sequences or reserved characters.
pub fn validate_safe_identifier(id: &str, entity_name: &str) -> Result<(), String> {
    const MAX_ID_LEN: usize = 128;

    // Decode URL-encoded characters first to prevent bypass via %2e%2e etc.
    let decoded = url_decode_complete(id);
    // Trim both ends: a leading dot/space must not smuggle a reserved name
    // (e.g. ".CON") or directory traversal past validation.
    let trimmed = decoded.trim_matches([' ', '.']);

    if trimmed.is_empty()
        || decoded != trimmed
        || decoded.len() > MAX_ID_LEN
        || decoded.contains('/')
        || decoded.contains('\\')
        || decoded.contains(':')
        || decoded.contains("..")
        || decoded.contains('\0')
        || decoded.chars().any(char::is_control)
    {
        return Err(format!(
            "Invalid {entity_name}: contains unsafe characters or exceeds length limit"
        ));
    }

    // Windows treats a device name followed by an extension as the device
    // itself ("NUL.txt", "CON.json"), so compare the stem before the first dot.
    // Windows ignores trailing spaces when matching device names, so
    // "CON .x" is still CON: trim the stem before comparing.
    let stem = trimmed.split('.').next().unwrap_or(trimmed).trim();
    if RESERVED_DEVICE_NAMES.contains(&stem.to_ascii_uppercase().as_str()) {
        return Err(format!(
            "Invalid {entity_name}: '{id}' is a reserved Windows device name"
        ));
    }

    Ok(())
}

/// Validate that a plugin ID is a simple name (no path traversal).
pub fn validate_plugin_id(plugin_id: &str) -> Result<(), String> {
    validate_safe_identifier(plugin_id, "plugin ID")
}

/// Validate that an override ID is a simple identifier (no path traversal).
pub fn validate_override_id(id: &str) -> Result<(), String> {
    validate_safe_identifier(id, "override ID")
}

/// Sanitize a user-supplied filename to prevent path traversal and injection attacks.
///
/// Returns an error if the filename is empty, contains path traversal components,
/// or contains disallowed characters. Does NOT add the `.prism.yaml` extension;
/// callers should use `ensure_prism_ext` afterward when needed.
pub fn sanitize_filename(name: &str) -> Result<String, String> {
    // Pre-process: strip characters that sanitize_base_filename would reject,
    // so they are silently removed instead of causing an error.
    // Prism filenames are always flat (no subdirectories), so directory
    // separators and control characters can be safely stripped.
    let preprocessed: String = name
        .chars()
        .filter(|c| *c != '/' && *c != '\\' && !c.is_control() && *c != '\0')
        .collect();

    let base = sanitize_base_filename(preprocessed).map_err(|e| e.to_string())?;

    if base.is_empty() {
        return Err("Filename must not be empty".to_owned());
    }

    // Prism-specific: only allow alphanumeric, hyphens, underscores, dots,
    // spaces, CJK characters, and parentheses
    let allowed: String = base
        .chars()
        .filter(|c| {
            c.is_ascii_alphanumeric()
                || *c == '-'
                || *c == '_'
                || *c == '.'
                || *c == ' '
                || *c == '('
                || *c == ')'
                || matches!(c, '\u{4e00}'..='\u{9fff}' // CJK Unified Ideographs
                    | '\u{3040}'..='\u{309f}' // Hiragana
                    | '\u{30a0}'..='\u{30ff}' // Katakana
                    | '\u{ac00}'..='\u{d7af}' // Hangul Syllables
                    | '\u{f900}'..='\u{faff}' // CJK Compatibility Ideographs
                )
        })
        .collect();

    if allowed.is_empty() {
        return Err("Filename contains no allowed characters".to_owned());
    }

    Ok(allowed)
}

#[must_use]
/// Ensure the filename ends with `.prism.yaml`.
pub fn ensure_prism_ext(name: &str) -> String {
    if name.ends_with(".prism.yaml") {
        name.to_owned()
    } else {
        format!("{name}.prism.yaml")
    }
}

#[must_use]
/// Count rule entries in block or flow YAML, including structured rows.
/// Match the editor's sequence and prepend/append/override counting contract.
/// This is an entry count, not validation of individual rule values.
pub fn count_rules(content: &str) -> usize {
    if let Some(count) = complete_raw_rule_count(content) {
        return count;
    }
    if let Ok(document) = serde_yaml::from_str::<serde_yaml::Value>(content) {
        if document.is_sequence() {
            return 0;
        }
        if document.as_str().is_some() {
            return content
                .lines()
                .map(str::trim)
                .filter(|line| {
                    serde_yaml::from_str::<serde_yaml::Value>(line).map_or_else(
                        // A complete quoted scalar can span lines that are
                        // not valid standalone YAML. Keep their raw count.
                        |_| line.contains(','),
                        |value| {
                            value.as_str().is_some_and(|text| text.contains(','))
                                || value.as_sequence().is_some_and(|rows| {
                                    rows.iter().any(|row| {
                                        row.as_str().is_some_and(|text| text.contains(','))
                                    })
                                })
                        },
                    )
                })
                .count();
        }
        if let Some(map) = document.as_mapping() {
            let Some(rules) = merged_mapping_get(map, "rules", 0) else {
                return 0;
            };
            if let Some(sequence) = rules.as_sequence() {
                return sequence.len();
            }
            if let Some(operations) = rules.as_mapping() {
                return ["$prepend", "$append", "$override"]
                    .iter()
                    .filter_map(|key| {
                        merged_mapping_get(operations, key, 0)
                            .and_then(serde_yaml::Value::as_sequence)
                    })
                    .map(Vec::len)
                    .sum();
            }
        }
        return 0;
    }
    let mut in_rules = false;
    let mut count = 0usize;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "rules:" {
            in_rules = true;
            continue;
        }
        if in_rules {
            if trimmed.starts_with("- ") && trimmed.contains(',') {
                count += 1;
            } else if !trimmed.starts_with('#')
                && !trimmed.is_empty()
                && !trimmed.starts_with('-')
                && !trimmed.starts_with('$')
            {
                // Hit a new top-level key — stop counting
                in_rules = false;
            }
        }
    }
    count
}

fn complete_raw_rule_count(content: &str) -> Option<usize> {
    let mut count = 0;
    for line in content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let row = strip_raw_rule_comment(line);
        let (raw_type, rest) = row.split_once(',')?;
        let rule_type = raw_type.trim_end_matches([' ', '\t']);
        if !rule_type.starts_with(|c: char| c.is_ascii_alphabetic())
            || !rule_type
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            || rest.trim().is_empty()
        {
            return None;
        }
        let fields = raw_rule_fields(row)?;
        let policy_index =
            if rule_type.eq_ignore_ascii_case("MATCH") || rule_type.eq_ignore_ascii_case("FINAL") {
                1
            } else {
                2
            };
        let policy_fields = fields.get(policy_index..)?;
        let structured_payload = is_regex_rule_type(rule_type)
            || ["AND", "OR", "NOT", "SUB-RULE"]
                .iter()
                .any(|kind| rule_type.eq_ignore_ascii_case(kind));
        if policy_fields
            .first()
            .is_none_or(|policy| policy.trim().is_empty())
            || fields.iter().enumerate().any(|(position, field)| {
                // Regex and logical payloads may contain ': ' as syntax.
                // Their policy/options still cannot be YAML mappings.
                if position == 1 && structured_payload {
                    return false;
                }
                field.char_indices().any(|(index, character)| {
                    character == ':'
                        && field
                            .get(index + 1..)
                            .is_none_or(|rest| rest.chars().next().is_none_or(char::is_whitespace))
                })
            })
        {
            return None;
        }
        count += 1;
    }
    (count > 0).then_some(count)
}

fn raw_rule_fields(line: &str) -> Option<Vec<&str>> {
    let rule_type = line.split_once(',')?.0.trim();
    if is_regex_rule_type(rule_type) {
        let first = line.find(',')?;
        let last = line.rfind(',')?;
        if first == last {
            return None;
        }
        return Some(vec![
            line.get(..first)?,
            line.get(first + 1..last)?,
            line.get(last + 1..)?,
        ]);
    }
    if !["AND", "OR", "NOT", "SUB-RULE"]
        .iter()
        .any(|kind| rule_type.eq_ignore_ascii_case(kind))
    {
        return Some(line.split(',').collect());
    }
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut field_start = 0usize;
    let mut type_field = true;
    let mut regex_depth = None;
    let mut fields = Vec::new();
    let mut escaped = false;
    let mut character_class = false;
    let mut named_class = false;
    for (index, character) in line.char_indices() {
        let in_regex = regex_depth.is_some();
        if in_regex && escaped {
            escaped = false;
            continue;
        }
        if in_regex && character == '\\' {
            escaped = true;
            continue;
        }
        if in_regex && character == '[' {
            if character_class
                && line
                    .get(index + 1..)
                    .is_some_and(|tail| tail.starts_with(':'))
            {
                named_class = true;
            }
            character_class = true;
            continue;
        }
        if in_regex && character == ']' {
            if named_class {
                named_class = false;
                continue;
            }
            character_class = false;
            continue;
        }
        if in_regex && character_class {
            continue;
        }
        if matches!(character, ',' | ')') && regex_depth == Some(depth) {
            regex_depth = None;
        }
        match character {
            '(' => {
                depth += 1;
                if regex_depth.is_none() {
                    field_start = index + 1;
                    type_field = true;
                }
            }
            ')' => {
                depth = depth.saturating_sub(1);
                if regex_depth.is_none() {
                    field_start = index + 1;
                    type_field = false;
                }
            }
            ',' => {
                if type_field
                    && !in_regex
                    && is_regex_rule_type(line.get(field_start..index)?.trim())
                {
                    regex_depth = Some(depth);
                }
                field_start = index + 1;
                type_field = false;
                if depth == 0 {
                    fields.push(line.get(start..index)?);
                    start = index + 1;
                }
            }
            _ => {}
        }
    }
    fields.push(line.get(start..)?);
    Some(fields)
}

fn strip_raw_rule_comment(rule: &str) -> &str {
    if rule
        .split_once(',')
        .is_some_and(|(kind, _)| is_regex_rule_type(kind.trim()))
    {
        return strip_regex_rule_comment(rule);
    }
    let Some(fields) = raw_rule_fields(rule) else {
        return rule;
    };
    let rule_type = fields.first().map_or("", |field| field.trim());
    let policy_index = usize::from(
        !rule_type.eq_ignore_ascii_case("MATCH") && !rule_type.eq_ignore_ascii_case("FINAL"),
    ) + 1;
    if fields.get(policy_index).is_none() {
        return rule;
    }
    let policy_start: usize = fields
        .iter()
        .take(policy_index)
        .map(|field| field.len() + 1)
        .sum();
    let comment = rule.char_indices().find(|&(index, character)| {
        character == '#'
            && index >= policy_start
            && rule
                .get(..index)
                .and_then(|prefix| prefix.chars().next_back())
                .is_some_and(char::is_whitespace)
    });
    comment
        .and_then(|(index, _)| rule.get(..index))
        .unwrap_or(rule)
        .trim_end()
}

fn strip_regex_rule_comment(rule: &str) -> &str {
    let Some(first) = rule.find(',') else {
        return rule;
    };
    let mut nesting = Vec::new();
    let mut escaped = false;
    let mut character_class = false;
    let mut named_class = false;
    let mut policy_start = None;
    for (index, character) in rule.char_indices().filter(|(index, _)| *index > first) {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '[' if character_class
                && rule
                    .get(index + 1..)
                    .is_some_and(|tail| tail.starts_with(':')) =>
            {
                named_class = true;
            }
            '[' => character_class = true,
            ']' if named_class => named_class = false,
            ']' => character_class = false,
            _ if character_class => {}
            '(' | '{' => nesting.push(character),
            ')' | '}' => {
                let _ = nesting.pop();
            }
            ',' if nesting.is_empty() => policy_start = Some(index + 1),
            '#' if nesting.is_empty()
                && rule
                    .get(..index)
                    .and_then(|prefix| prefix.chars().next_back())
                    .is_some_and(char::is_whitespace)
                && policy_start
                    .and_then(|start| rule.get(start..index))
                    .is_some_and(|policy| !policy.trim().is_empty()) =>
            {
                // A later comma may still terminate a raw regex payload.
                // Require quoted YAML for this ambiguous form rather than
                // silently discarding part of the expression.
                let builtin_policy = policy_start
                    .and_then(|start| rule.get(start..index))
                    .is_some_and(|policy| {
                        BUILTIN_POLICIES
                            .iter()
                            .any(|builtin| builtin.eq_ignore_ascii_case(policy.trim()))
                    });
                if !builtin_policy && rule.get(index..).is_some_and(|tail| tail.contains(',')) {
                    return "";
                }
                return rule.get(..index).unwrap_or(rule).trim_end();
            }
            _ => {}
        }
    }
    rule.trim_end()
}

fn is_regex_rule_type(field: &str) -> bool {
    field
        .get(field.len().saturating_sub(6)..)
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case("-REGEX"))
        && field.starts_with(|character: char| character.is_ascii_alphabetic())
        && field
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Sanitize a rule filename and resolve its full path within the prism directory.
/// Returns an error if the filename is invalid or doesn't end with `.prism.yaml`.
pub fn resolve_rule_path(
    prism_dir: &std::path::Path,
    filename: &str,
) -> Result<std::path::PathBuf, String> {
    let safe = sanitize_filename(filename)?;
    if !safe.ends_with(".prism.yaml") {
        return Err("Filename must end with .prism.yaml".to_owned());
    }
    Ok(prism_dir.join(&safe))
}

#[must_use]
/// Detect the source format of rule text.
pub fn detect_source(content: &str) -> &'static str {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return "empty";
    }

    // Performance optimization: Count both Surge and Clash format rule lines
    // in a single pass over lines to avoid iterating over rule text twice.
    let mut surge_count = 0usize;
    let mut clash_count = 0usize;

    for line in trimmed.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if t.contains(',') {
            if t.starts_with("- ") {
                clash_count += 1;
            } else if !t.starts_with('-') {
                surge_count += 1;
            }
        }
    }

    if clash_count > surge_count {
        "clash"
    } else if surge_count > 0 {
        "surge"
    } else {
        "unknown"
    }
}

#[must_use]
/// Convert raw rule text (Surge/S-R or Clash format) into .prism.yaml content.
pub fn normalize_to_prism_yaml(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Do not turn an incomplete physical quoted line into a different raw
    // rule. Multiline quoted YAML rules need a separate import contract.
    if trimmed.lines().any(|line| {
        let trimmed_line = line.trim();
        let item = clash_rule_item(trimmed_line);
        if !item.starts_with(['\'', '"']) {
            return false;
        }
        if trimmed.starts_with('[') {
            let row = item.strip_suffix(']').unwrap_or(item).trim_end();
            serde_yaml::from_str::<Vec<String>>(&format!("[{row}\n]")).is_err()
        } else {
            serde_yaml::from_str::<String>(item).is_err()
        }
    }) {
        return String::new();
    }
    // Decode complete Clash sequences before the line-oriented fallback so
    // aliases and anchors carry their rule text into policy replacement.
    if let Ok(serde_yaml::Value::Sequence(items)) = serde_yaml::from_str(trimmed) {
        if items.is_empty() {
            return String::new();
        }
        let Some(rows) = items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(|rule| replace_policy_with_template(rule, BUILTIN_POLICIES))
            })
            .collect::<Option<Vec<_>>>()
        else {
            return String::new();
        };
        return serde_yaml::to_string(&serde_json::json!({"rules": {"$append": rows}}))
            .unwrap_or_default();
    }
    if trimmed.lines().any(|line| {
        let item = clash_rule_item(line.trim());
        !item.is_empty()
            && !item.starts_with(['#', '\'', '"'])
            && strip_raw_rule_comment(item).is_empty()
    }) {
        return String::new();
    }
    let rows: Vec<String> = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let item = clash_rule_item(line);
            let quoted = item.starts_with(['\'', '"']);
            let decoded = if quoted {
                serde_yaml::from_str::<String>(item).unwrap_or_else(|_| item.to_owned())
            } else {
                strip_raw_rule_comment(item).to_owned()
            };
            replace_policy_with_template(&decoded, BUILTIN_POLICIES)
        })
        .collect();
    if rows.is_empty() {
        return String::new();
    }
    // Rule text is data: YAML syntax such as ': ' and '#' inside a pattern
    // must not turn an imported row into a mapping or truncate its value.
    serde_yaml::to_string(&serde_json::json!({"rules": {"$append": rows}})).unwrap_or_default()
}

/// Replace the policy field in a rule line with {{proxy}} if it's not a built-in policy.
/// This makes imported rules cross-subscription compatible.
///
/// Standard rules: "DOMAIN-SUFFIX,example.com,Proxy" → "DOMAIN-SUFFIX,example.com,{{proxy}}"
/// MATCH/FINAL:   "MATCH,Proxy" → "MATCH,{{proxy}}"
///
/// Top-level fields keep logical conditions and regex payloads intact.
pub(super) fn replace_policy_with_template(rule: &str, builtin: &[&str]) -> String {
    let Some(fields) = raw_rule_fields(rule) else {
        return rule.to_owned();
    };
    let rule_type = fields.first().map_or("", |field| field.trim());
    if rule_type.eq_ignore_ascii_case("SUB-RULE") {
        return rule.to_owned();
    }
    let policy_index = usize::from(
        !rule_type.eq_ignore_ascii_case("MATCH") && !rule_type.eq_ignore_ascii_case("FINAL"),
    ) + 1;
    let Some(policy) = fields.get(policy_index) else {
        return rule.to_owned();
    };
    if builtin
        .iter()
        .any(|value| value.eq_ignore_ascii_case(policy.trim()))
    {
        return rule.to_owned();
    }
    fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            if index == policy_index {
                "{{proxy}}"
            } else {
                *field
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn clash_rule_item(line: &str) -> &str {
    line.strip_prefix('-')
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(line, str::trim_start)
}

/// Read and parse a JSON file from the prism directory.
/// Returns the default value if the file does not exist.
pub fn read_json<T: serde::de::DeserializeOwned>(
    dir: &std::path::Path,
    filename: &str,
    default: fn() -> T,
) -> Result<T, String> {
    let path = dir.join(filename);
    if !path.exists() {
        return Ok(default());
    }
    let content =
        std::fs::read_to_string(&path).map_err(|e| format!("Failed to read {filename}: {e}"))?;
    serde_json::from_str(&content).map_err(|e| format!("Failed to parse {filename}: {e}"))
}

/// Write a serializable value as pretty-printed JSON to the prism directory.
pub fn write_json<T: serde::Serialize>(
    dir: &std::path::Path,
    filename: &str,
    data: &T,
) -> Result<(), String> {
    let path = dir.join(filename);
    let content = serde_json::to_string_pretty(data)
        .map_err(|e| format!("Failed to serialize {filename}: {e}"))?;
    crate::core_manager::write_file_secure(&path, &content)
}

/// Read and parse groups.json from the prism directory.
pub fn read_groups(prism_dir: &std::path::Path) -> Result<RuleGroups, String> {
    read_json(prism_dir, "groups.json", || RuleGroups {
        groups: Vec::new(),
    })
}

/// Write groups.json to the prism directory.
pub fn write_groups(prism_dir: &std::path::Path, groups: &RuleGroups) -> Result<(), String> {
    write_json(prism_dir, "groups.json", groups)
}

/// Read `auto_apply` from settings.json in prism directory.
pub fn read_prism_settings(prism_dir: &std::path::Path) -> Result<PrismSettings, String> {
    read_json(prism_dir, "settings.json", || PrismSettings {
        auto_apply: false,
    })
}

/// Write settings.json to the prism directory.
pub fn write_prism_settings(
    prism_dir: &std::path::Path,
    settings: &PrismSettings,
) -> Result<(), String> {
    write_json(prism_dir, "settings.json", settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flow_import_accepts_closed_quoted_rows_and_rejects_empty_sequences() {
        let normalized =
            normalize_to_prism_yaml("[\n'MATCH,DIRECT',\n'DOMAIN,example.com,REJECT'\n]");
        let document: serde_yaml::Value = serde_yaml::from_str(&normalized).unwrap();
        assert_eq!(document["rules"]["$append"][0], "MATCH,DIRECT");
        assert_eq!(document["rules"]["$append"][1], "DOMAIN,example.com,REJECT");
        let paired = normalize_to_prism_yaml("[\n'MATCH,DIRECT', 'MATCH,REJECT'\n]");
        let pair: serde_yaml::Value = serde_yaml::from_str(&paired).unwrap();
        assert_eq!(pair["rules"]["$append"].as_sequence().unwrap().len(), 2);
        assert!(normalize_to_prism_yaml("[]").is_empty());
        assert!(normalize_to_prism_yaml("[\n# no rules\n]").is_empty());
    }

    #[test]
    fn ambiguous_raw_regex_comments_require_quoted_yaml() {
        let rule = "PROCESS-NAME-REGEX,^a,b #tag$,DIRECT";
        assert!(normalize_to_prism_yaml(rule).is_empty());
        let normalized = normalize_to_prism_yaml(&format!("- '{rule}'"));
        let document: serde_yaml::Value = serde_yaml::from_str(&normalized).unwrap();
        assert_eq!(document["rules"]["$append"][0], rule);
        assert_eq!(
            strip_raw_rule_comment("PROCESS-NAME-REGEX,^a,b$,DIRECT # note"),
            "PROCESS-NAME-REGEX,^a,b$,DIRECT"
        );
    }

    #[test]
    fn anchored_clash_rows_are_resolved_before_policy_replacement() {
        let normalized = normalize_to_prism_yaml(
            "- &direct 'DOMAIN,example.com,DIRECT'\n- *direct\n- &proxy MATCH,Proxy\n- *proxy",
        );
        let document: serde_yaml::Value = serde_yaml::from_str(&normalized).unwrap();
        let rows = document["rules"]["$append"].as_sequence().unwrap();
        assert_eq!(rows[0], "DOMAIN,example.com,DIRECT");
        assert_eq!(rows[1], rows[0]);
        assert_eq!(rows[2], "MATCH,{{proxy}}");
        assert_eq!(rows[3], rows[2]);
        assert!(normalize_to_prism_yaml("- {rule: MATCH,DIRECT}").is_empty());
    }

    #[test]
    fn quoted_clash_rows_are_decoded_before_policy_replacement() {
        let normalized = normalize_to_prism_yaml(
            "- 'DOMAIN,example.com,DIRECT'\n- \"MATCH,Proxy\"\nDOMAIN,raw.example,REJECT",
        );
        let document: serde_yaml::Value = serde_yaml::from_str(&normalized).unwrap();
        assert_eq!(document["rules"]["$append"][0], "DOMAIN,example.com,DIRECT");
        assert_eq!(document["rules"]["$append"][1], "MATCH,{{proxy}}");
        assert_eq!(document["rules"]["$append"][2], "DOMAIN,raw.example,REJECT");
        let spaced = normalize_to_prism_yaml("-  'MATCH,DIRECT'\n-\t\"MATCH,Proxy\"");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&spaced).unwrap();
        assert_eq!(parsed["rules"]["$append"][0], "MATCH,DIRECT");
        assert_eq!(parsed["rules"]["$append"][1], "MATCH,{{proxy}}");
        let drop_and_proxy =
            normalize_to_prism_yaml("- \"MATCH,REJECT-DROP\"\n- \"MATCH,NamedProxy\"");
        let preserved: serde_yaml::Value = serde_yaml::from_str(&drop_and_proxy).unwrap();
        assert_eq!(preserved["rules"]["$append"][0], "MATCH,REJECT-DROP");
        assert_eq!(preserved["rules"]["$append"][1], "MATCH,{{proxy}}");
    }

    #[test]
    fn multiline_quoted_imports_are_rejected_instead_of_publishing_quote_fragments() {
        assert!(normalize_to_prism_yaml("'DOMAIN,a,DIRECT\nDOMAIN,b,REJECT'").is_empty());
        assert!(normalize_to_prism_yaml("- \"DOMAIN,a,DIRECT\n  continued\"").is_empty());
    }

    #[test]
    fn imported_raw_comments_do_not_become_rule_options() {
        let normalized = normalize_to_prism_yaml(concat!(
            "IP-CIDR,192.0.2.0/24,DIRECT,no-resolve # local route\n",
            "DOMAIN,foo#bar,DIRECT\n",
            "'DOMAIN,foo # literal,DIRECT'\n",
            "DOMAIN-REGEX,^(?: [ab])?example[.]com$,DIRECT # regex\n",
            "DOMAIN-REGEX,^(?:[ #])?example[.]com$,DIRECT\n",
            "DOMAIN-REGEX,^a{1,3}$,DIRECT # match a, then stop\n",
        ));
        let document: serde_yaml::Value = serde_yaml::from_str(&normalized).unwrap();
        let rows = &document["rules"]["$append"];
        assert_eq!(rows[0], "IP-CIDR,192.0.2.0/24,DIRECT,no-resolve");
        assert_eq!(rows[1], "DOMAIN,foo#bar,DIRECT");
        assert_eq!(rows[2], "DOMAIN,foo # literal,DIRECT");
        assert_eq!(rows[3], "DOMAIN-REGEX,^(?: [ab])?example[.]com$,DIRECT");
        assert_eq!(rows[4], "DOMAIN-REGEX,^(?:[ #])?example[.]com$,DIRECT");
        assert_eq!(rows[5], "DOMAIN-REGEX,^a{1,3}$,DIRECT");
    }

    #[test]
    fn compound_imports_replace_only_the_outer_policy() {
        let raw = concat!(
            "AND,((DOMAIN,baidu.com),(NETWORK,UDP)),DIRECT # outer: comment\n",
            "AND,((DOMAIN-REGEX,^(?:[ #])?a$),(NETWORK,UDP)),Proxy,no-resolve\n",
            "RULE-SET,work-REGEX,Team[,no-resolve\n",
            "PROCESS-NAME,agent(.exe,OldProxy\n",
            "SUB-RULE,(NETWORK,tcp),rule1\n",
            "DOMAIN-REGEX,^a{1,3}$,DIRECT\n",
            "DOMAIN-REGEX,^a{1,3}$,Proxy\n",
        );
        let document: serde_yaml::Value =
            serde_yaml::from_str(&normalize_to_prism_yaml(raw)).unwrap();
        let rows = &document["rules"]["$append"];
        assert_eq!(rows[0], "AND,((DOMAIN,baidu.com),(NETWORK,UDP)),DIRECT");
        assert_eq!(
            rows[1],
            "AND,((DOMAIN-REGEX,^(?:[ #])?a$),(NETWORK,UDP)),{{proxy}},no-resolve"
        );
        assert_eq!(rows[2], "RULE-SET,work-REGEX,{{proxy}},no-resolve");
        assert_eq!(rows[3], "PROCESS-NAME,agent(.exe,{{proxy}}");
        assert_eq!(rows[4], "SUB-RULE,(NETWORK,tcp),rule1");
        assert_eq!(rows[5], "DOMAIN-REGEX,^a{1,3}$,DIRECT");
        assert_eq!(rows[6], "DOMAIN-REGEX,^a{1,3}$,{{proxy}}");
        assert_eq!(
            replace_policy_with_template(
                "AND,((DOMAIN-REGEX,[[:^alpha:]()#]),(NETWORK,tcp)),Proxy",
                BUILTIN_POLICIES,
            ),
            "AND,((DOMAIN-REGEX,[[:^alpha:]()#]),(NETWORK,tcp)),{{proxy}}"
        );
    }

    #[test]
    fn raw_rule_count_ignores_inline_comments_and_preserves_lines() {
        assert_eq!(count_rules("note,one: two,three"), 0);
        assert_eq!(count_rules("DOMAIN,example.com,DIRECT"), 1);
        assert_eq!(
            count_rules("MATCH,DIRECT # reason: local\nDOMAIN,b.example,DIRECT"),
            2
        );
        assert_eq!(count_rules("DOMAIN ,example.com,DIRECT"), 1);
        assert_eq!(
            raw_rule_fields("RULE-SET,work-REGEX,Team[,no-resolve").unwrap(),
            ["RULE-SET", "work-REGEX", "Team[", "no-resolve"]
        );
        assert_eq!(
            count_rules("DOMAIN-REGEX,^(?: [ab])?example[.]com$,DIRECT"),
            1
        );
        assert_eq!(count_rules(r"DOMAIN-REGEX,^(?: foo\()$,DIRECT"), 1);
        assert_eq!(count_rules("DOMAIN-REGEX,^(?: foo[(])$,DIRECT"), 1);
        assert_eq!(
            count_rules(r"AND,((DOMAIN-REGEX,^(?: foo\()$),(NETWORK,UDP)),REJECT"),
            1
        );
        assert_eq!(count_rules("PROCESS-NAME,[app,DIRECT"), 1);
        assert_eq!(count_rules("DOMAIN,a,DIRECT: value"), 0);
        assert_eq!(
            count_rules("rules: ['MATCH,DIRECT']\nDOMAIN,a,DIRECT: value"),
            1
        );
        assert_eq!(count_rules("|\n  - MATCH,DIRECT\n"), 1);
        assert_eq!(count_rules("notes # one,two"), 0);
        assert_eq!(count_rules("# one,two"), 0);
        assert_eq!(count_rules("MATCH,DIRECT # one,two"), 1);
        assert_eq!(count_rules("'DOMAIN,foo#bar,DIRECT'"), 1);
        assert_eq!(count_rules("'DOMAIN,a,DIRECT\nDOMAIN,b,REJECT'"), 2);
        assert_eq!(count_rules("DOMAIN,a.com,DIRECT\nDOMAIN,b.com,REJECT\n"), 2);
    }

    #[test]
    fn rule_count_matches_flow_and_structured_editor_counts() {
        assert_eq!(count_rules("- MATCH,DIRECT\n- 'DOMAIN,a.com,Proxy'"), 0);
        assert_eq!(count_rules("match,DIRECT # note: local"), 1);
        assert_eq!(count_rules("- match,DIRECT"), 0);
        assert_eq!(count_rules("- metadata: ['MATCH,DIRECT']"), 0);
        assert_eq!(
            count_rules("rules: {$prepend: ['DOMAIN,a.com,DIRECT'], $append: []}"),
            1
        );
        assert_eq!(
            count_rules(concat!(
                "rules:\n",
                "  $prepend: ['DOMAIN,a.com,DIRECT']\n",
                "  $append: [{type: DOMAIN, value: b.com, policy: DIRECT}]\n",
                "  $override: ['MATCH,REJECT']\n",
            )),
            3
        );
        assert_eq!(count_rules("rules: [{type: MATCH, policy: DIRECT}]"), 1);
        assert_eq!(count_rules("metadata: ['not,a,rule']"), 0);
    }

    #[test]
    fn test_validate_plugin_id_ok() {
        assert!(validate_plugin_id("my-plugin").is_ok());
        assert!(validate_plugin_id("plugin_123").is_ok());
    }

    #[test]
    fn test_validate_plugin_id_unsafe_chars() {
        assert!(validate_plugin_id("../etc/passwd").is_err());
        assert!(validate_plugin_id("plugin:stream").is_err());
        assert!(validate_plugin_id("plugin\r\n").is_err());
        assert!(validate_plugin_id("CON").is_err());
        assert!(validate_plugin_id("nul").is_err());
        assert!(validate_plugin_id("C:").is_err());
        assert!(validate_plugin_id("plugin. ").is_err());
        // Reserved names stay reserved with an extension or leading dot/space.
        assert!(validate_plugin_id("nul.plugin").is_err());
        assert!(validate_plugin_id("CON.txt").is_err());
        assert!(validate_plugin_id("COM1.log").is_err());
        assert!(validate_plugin_id(".CON").is_err());
        assert!(validate_plugin_id(".").is_err());
        assert!(validate_plugin_id("COM0").is_err());
        assert!(validate_plugin_id("LPT0").is_err());
        assert!(validate_plugin_id("COM\u{b9}").is_err());
        assert!(validate_plugin_id("LPT\u{b3}.txt").is_err());
        assert!(validate_plugin_id("CONIN$").is_err());
        assert!(validate_plugin_id("conout$").is_err());
        assert!(validate_plugin_id("CON .x").is_err());
    }

    #[test]
    fn test_validate_override_id() {
        assert!(validate_override_id("550e8400-e29b-41d4-a716-446655440000").is_ok());
        assert!(validate_override_id("custom_override_1").is_ok());
        assert!(validate_override_id("../etc/passwd").is_err());
        assert!(validate_override_id("override:stream").is_err());
        assert!(validate_override_id("override\r\n").is_err());
        assert!(validate_override_id("CON").is_err());
        assert!(validate_override_id("nul.txt").is_err());
    }
}
