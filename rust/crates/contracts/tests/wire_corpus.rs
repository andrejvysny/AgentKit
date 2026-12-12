//! AK-C.1: the wire fixture corpus in `tests/fixtures/wire/` records wire
//! values as released: run frame types and shapes, warning codes, error codes,
//! tool names and task kinds. These tests fail when a released value is no
//! longer defined. Additions never fail; removals and renames always do.
//!
//! Values the contracts crate owns are checked against its schema bundle and
//! DTOs. Values that a higher-layer crate owns (tool names, task kinds, error
//! codes) are checked against that crate's source text, so this crate gains no
//! dependency on them.

use agentkit_contracts::{AiRunEventType, AiToolErrorPhase, schemas};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

const POLICY: &str = "A released wire value may not be removed or renamed (NG-15 policy, \
AK-C.1 corpus). Restore it, or take the change through its own work package with an ADR and \
a CONTRACT_VERSION decision. Do not edit tests/fixtures/wire/ to make this pass; see its README.md.";

fn manifest_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn repo_root() -> PathBuf {
    manifest_dir().join("../../..")
}

fn wire(name: &str) -> Value {
    let path = manifest_dir().join("tests/fixtures/wire").join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("fixture values are an array")
        .iter()
        .map(|item| item.as_str().expect("fixture value is a string").to_owned())
        .collect()
}

fn assert_none(violations: Vec<String>) {
    assert!(
        violations.is_empty(),
        "released wire values are missing or changed:\n  - {}\n\n{POLICY}",
        violations.join("\n  - ")
    );
}

// ---------------------------------------------------------------------------
// Source text of the owning crates.

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn crate_source(name: &str) -> String {
    let dir = manifest_dir().join("..").join(name).join("src");
    assert!(
        dir.is_dir(),
        "fixture names crate `{name}`, which has no src/ under rust/crates/; \
         if it moved, update the locator in the fixture (never its values)"
    );
    let mut files = Vec::new();
    rust_files(&dir, &mut files);
    files
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

fn literal_in(crates: &[String], value: &str) -> bool {
    let needle = format!("\"{value}\"");
    crates
        .iter()
        .any(|name| crate_source(name).contains(&needle))
}

fn crate_file(path: &str) -> String {
    let path = manifest_dir().join("..").join(path);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn compact(source: &str) -> String {
    source.chars().filter(|ch| !ch.is_whitespace()).collect()
}

fn literal_after(text: &str) -> Option<String> {
    let rest = text.strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_owned())
}

/// The text of a const initializer, from after `=` to its terminating `;`.
fn const_initializer<'a>(source: &'a str, name: &str) -> Option<&'a str> {
    let marker = format!("const {name}:");
    let start = source.find(&marker)? + marker.len();
    let rest = &source[start..];
    let eq = rest.find('=')?;
    let body = &rest[eq + 1..];
    let mut in_string = false;
    let mut escaped = false;
    for (index, ch) in body.char_indices() {
        match ch {
            _ if escaped => escaped = false,
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            ';' if !in_string => return Some(&body[..index]),
            _ => {}
        }
    }
    None
}

/// The string values of a `&str` or `[&str; N]` const, following constants it
/// names (`defs::RUN`, `MEMORY_SEARCH`) within the same crate.
fn resolve_const(source: &str, name: &str, depth: usize) -> Result<Vec<String>, String> {
    if depth > 8 {
        return Err(format!("const `{name}` nests too deeply"));
    }
    let init = const_initializer(source, name).ok_or_else(|| format!("no `const {name}:`"))?;
    let mut values = Vec::new();
    let mut chars = init.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if ch == '"' {
            let mut literal = String::new();
            let mut escaped = false;
            for (_, next) in chars.by_ref() {
                match next {
                    _ if escaped => {
                        literal.push(next);
                        escaped = false;
                    }
                    '\\' => escaped = true,
                    '"' => break,
                    _ => literal.push(next),
                }
            }
            values.push(literal);
        } else if ch.is_ascii_alphabetic() || ch == '_' {
            let mut end = index + ch.len_utf8();
            while let Some(&(at, next)) = chars.peek() {
                if next.is_ascii_alphanumeric() || next == '_' || next == ':' {
                    end = at + next.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            let path = &init[index..end];
            let last = path.rsplit("::").next().unwrap_or(path);
            if last.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && last
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            {
                values.extend(resolve_const(source, last, depth + 1)?);
            }
        }
    }
    Ok(values)
}

fn markdown_section<'a>(doc: &'a str, heading: &str) -> Option<&'a str> {
    let start = doc.find(&format!("\n{heading}\n"))? + 1;
    let level = heading.chars().take_while(|c| *c == '#').count();
    let body = &doc[start + heading.len()..];
    let end = body
        .lines()
        .scan(0usize, |offset, line| {
            let at = *offset;
            *offset += line.len() + 1;
            Some((at, line))
        })
        .find(|(_, line)| {
            let hashes = line.chars().take_while(|c| *c == '#').count();
            hashes > 0 && hashes <= level && line[hashes..].starts_with(' ')
        })
        .map_or(body.len(), |(at, _)| at);
    Some(&body[..end])
}

fn docs_contracts() -> String {
    std::fs::read_to_string(repo_root().join("docs/contracts.md")).expect("docs/contracts.md")
}

// ---------------------------------------------------------------------------
// Schema shapes.

fn describe(schema: &Value, required: bool) -> String {
    let base = if let Some(value) = schema.get("const") {
        format!("const:{value}")
    } else if let Some(arms) = schema.get("anyOf").and_then(Value::as_array) {
        let consts: Option<Vec<String>> = arms
            .iter()
            .map(|arm| {
                arm.get("const").map(|value| match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
            })
            .collect();
        match consts {
            Some(mut consts) if !consts.is_empty() => {
                consts.sort();
                format!("enum:{}", consts.join("|"))
            }
            _ => {
                let mut kinds: Vec<_> = arms.iter().map(|arm| describe(arm, true)).collect();
                kinds.sort();
                kinds.dedup();
                format!("union:{}", serde_json::to_string(&kinds).unwrap())
            }
        }
    } else {
        match schema.get("type") {
            None => "any".to_owned(),
            Some(Value::String(kind)) => kind.clone(),
            Some(Value::Array(kinds)) => kinds
                .iter()
                .map(|kind| kind.as_str().unwrap_or_default())
                .collect::<Vec<_>>()
                .join(","),
            Some(other) => other.to_string(),
        }
    };
    if required { base } else { format!("{base}?") }
}

fn walk(schema: &Value, path: String, required: bool, out: &mut Map<String, Value>) {
    out.insert(path.clone(), Value::String(describe(schema, required)));
    if schema.get("type") == Some(&Value::from("object")) {
        flatten_into(schema, &format!("{path}."), out);
    }
    if schema.get("type") == Some(&Value::from("array"))
        && let Some(items) = schema.get("items").filter(|items| items.is_object())
    {
        walk(items, format!("{path}[]"), true, out);
    }
}

fn flatten_into(schema: &Value, prefix: &str, out: &mut Map<String, Value>) {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for (name, property) in properties {
        walk(
            property,
            format!("{prefix}{name}"),
            required.contains(&name.as_str()),
            out,
        );
    }
}

/// `path -> descriptor`, the same flattening the fixture was recorded with.
fn flatten(schema: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    flatten_into(schema, "", &mut out);
    out
}

fn split_optional(descriptor: &str) -> (&str, bool) {
    descriptor
        .strip_suffix('?')
        .map_or((descriptor, false), |base| (base, true))
}

/// A released descriptor stays valid when the current one is identical, or
/// when both are enums with the same optionality and the current one is a
/// superset (an added member is an addition).
fn shape_violation(path: &str, released: &str, current: Option<&str>) -> Option<String> {
    let Some(current) = current else {
        return Some(format!("{path}: removed (was `{released}`)"));
    };
    if released == current {
        return None;
    }
    let (released_base, released_optional) = split_optional(released);
    let (current_base, current_optional) = split_optional(current);
    if released_optional == current_optional
        && let (Some(old), Some(new)) = (
            released_base.strip_prefix("enum:"),
            current_base.strip_prefix("enum:"),
        )
    {
        let new: Vec<&str> = new.split('|').collect();
        let missing: Vec<&str> = old.split('|').filter(|v| !new.contains(v)).collect();
        if missing.is_empty() {
            return None;
        }
        return Some(format!(
            "{path}: enum members removed: {}",
            missing.join(", ")
        ));
    }
    Some(format!("{path}: was `{released}`, now `{current}`"))
}

fn shape_violations(label: &str, released: &Value, current: &Map<String, Value>) -> Vec<String> {
    let released = released.as_object().expect("released shape is an object");
    let mut violations: Vec<_> = released
        .iter()
        .filter_map(|(path, descriptor)| {
            shape_violation(
                path,
                descriptor.as_str().unwrap(),
                current.get(path).and_then(Value::as_str),
            )
        })
        .map(|violation| format!("{label} {violation}"))
        .collect();
    for (path, descriptor) in current {
        if released.contains_key(path) || split_optional(descriptor.as_str().unwrap()).1 {
            continue;
        }
        let parent = path
            .strip_suffix("[]")
            .or_else(|| path.rsplit_once('.').map(|(parent, _)| parent));
        if parent.is_none_or(|parent| released.contains_key(parent)) {
            violations.push(format!("{label} {path}: newly required"));
        }
    }
    violations
}

fn frame_violations(released: &Value, union: &Value) -> Vec<String> {
    let mut current = Map::new();
    for arm in union["anyOf"]
        .as_array()
        .expect("AiRunEventSchema is a union")
    {
        if let Some(kind) = arm["properties"]["type"]["const"].as_str() {
            current.insert(kind.to_owned(), Value::Object(flatten(arm)));
        }
    }
    let mut violations = Vec::new();
    for (kind, shape) in released.as_object().unwrap() {
        match current.get(kind).and_then(Value::as_object) {
            Some(now) => violations.extend(shape_violations(kind, shape, now)),
            None => violations.push(format!("frame `{kind}`: removed")),
        }
    }
    violations
}

fn schema_enum(name: &str) -> Vec<String> {
    let schema = schemas()
        .get(name)
        .unwrap_or_else(|| panic!("schema `{name}` is not in the bundle"));
    schema["anyOf"]
        .as_array()
        .unwrap_or_else(|| panic!("schema `{name}` is not an enum"))
        .iter()
        .filter_map(|arm| arm["const"].as_str().map(str::to_owned))
        .collect()
}

// ---------------------------------------------------------------------------
// Vocabularies.

fn vocabulary_violations(vocabulary: &Value) -> Vec<String> {
    let name = vocabulary["name"].as_str().unwrap();
    let values = strings(&vocabulary["values"]);
    let mut violations = Vec::new();
    let mut missing = |source: &str, value: &str| {
        violations.push(format!("{name}: `{value}` is not defined by {source}"));
    };
    if let Some(schema) = vocabulary["schema"].as_str() {
        let members = schema_enum(schema);
        for value in values.iter().filter(|v| !members.contains(v)) {
            missing(&format!("schema {schema}"), value);
        }
    }
    if let Some(crates) = vocabulary["rust"]["literalIn"].as_array() {
        let crates: Vec<String> = crates
            .iter()
            .map(|c| c.as_str().unwrap().to_owned())
            .collect();
        for value in values.iter().filter(|v| !literal_in(&crates, v)) {
            missing(&format!("a string literal in {crates:?}"), value);
        }
    }
    if let Some(locator) = vocabulary["rust"]["const"].as_object() {
        let owner = locator["crate"].as_str().unwrap();
        let constant = locator["name"].as_str().unwrap();
        match resolve_const(&crate_source(owner), constant, 0) {
            Ok(defined) => {
                for value in values.iter().filter(|v| !defined.contains(v)) {
                    missing(&format!("{owner}::{constant}"), value);
                }
            }
            Err(error) => violations.push(format!(
                "{name}: cannot read {owner}::{constant} ({error}); if it moved, update the \
                 locator in the fixture (never its values)"
            )),
        }
    }
    if let Some(heading) = vocabulary["docs"].as_str() {
        let doc = docs_contracts();
        match markdown_section(&doc, heading) {
            Some(section) => {
                for value in &values {
                    if !section
                        .lines()
                        .any(|line| line.starts_with(&format!("| `{value}` |")))
                    {
                        violations.push(format!(
                            "{name}: `{value}` has no row in docs/contracts.md `{heading}`"
                        ));
                    }
                }
            }
            None => violations.push(format!("{name}: docs/contracts.md has no `{heading}`")),
        }
    }
    violations
}

fn corpus_violations(file: &str) -> Vec<String> {
    wire(file)["vocabularies"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(vocabulary_violations)
        .collect()
}

/// `(code, status)` pairs the HTTP adapter can answer with: explicit
/// `Problem::new(status, "code")` calls, `Problem::host` match arms, and codes
/// passed to `Problem::host` that fall to its default arm.
fn problem_pairs(source: &str) -> Vec<(String, u64)> {
    let compact = compact(source);
    let mut pairs = Vec::new();
    for (at, _) in compact.match_indices("Problem::new(") {
        let rest = &compact[at + "Problem::new(".len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            continue;
        }
        if let Some(code) = rest[digits.len()..]
            .strip_prefix(',')
            .and_then(literal_after)
        {
            pairs.push((code, digits.parse().unwrap()));
        }
    }
    let host = compact
        .find("pubfnhost(")
        .map(|at| &compact[at..])
        .and_then(|rest| Some(&rest[rest.find("matchcode{")?..]));
    let mut default_status = None;
    let mut explicit: Vec<String> = Vec::new();
    if let Some(body) = host {
        let mut pending: Vec<String> = Vec::new();
        let mut index = 0;
        while index < body.len() {
            let rest = &body[index..];
            if let Some(code) = literal_after(rest) {
                index += code.len() + 2;
                pending.push(code);
            } else if let Some(after) = rest.strip_prefix("=>") {
                let after = after.trim_start_matches('{');
                let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
                if let Ok(status) = digits.parse::<u64>() {
                    for code in pending.drain(..) {
                        explicit.push(code.clone());
                        pairs.push((code, status));
                    }
                }
                index += 2;
            } else if let Some(after) = rest.strip_prefix("_=>") {
                let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
                default_status = digits.parse::<u64>().ok();
                break;
            } else {
                index += rest.chars().next().map_or(1, char::len_utf8);
            }
        }
    }
    if let Some(status) = default_status {
        for (at, _) in compact.match_indices("Problem::host(") {
            // A code with its own match arm never reaches the default arm.
            if let Some(code) = literal_after(&compact[at + "Problem::host(".len()..])
                && !explicit.contains(&code)
            {
                pairs.push((code, status));
            }
        }
    }
    pairs
}

// These two MCP paths pass computed codes to Problem::new. Keep each scan
// attached to the match that supplies the arguments to that constructor.
fn mcp_configuration_problem_pairs(source: &str) -> Vec<(String, u64)> {
    let compact = compact(source);
    let Some((arms, _)) = compact
        .split_once("let(status,code)=matcherror{")
        .and_then(|(_, tail)| tail.split_once("};Problem::new(status,code,"))
    else {
        return Vec::new();
    };
    arms.match_indices("=>(")
        .filter_map(|(index, _)| {
            let (status, rest) = arms[index + 3..].split_once(',')?;
            Some((literal_after(rest)?, status.parse().ok()?))
        })
        .collect()
}

fn managed_input_problem_pairs(source: &str) -> Vec<(String, u64)> {
    let compact = compact(source);
    let Some((arms, constructor)) = compact
        .split_once("letcode=matchreason{")
        .and_then(|(_, tail)| tail.split_once("};Problem::new("))
    else {
        return Vec::new();
    };
    let Some(status) = constructor
        .split_once(",code,")
        .and_then(|(status, _)| status.parse().ok())
    else {
        return Vec::new();
    };
    arms.match_indices("=>")
        .filter_map(|(index, _)| {
            literal_after(arms[index + 2..].trim_start_matches('{')).map(|code| (code, status))
        })
        .collect()
}

fn problem_status_violation(code: &str, status: u64, pairs: &[(String, u64)]) -> Option<String> {
    let mut actual: Vec<_> = pairs
        .iter()
        .filter(|(candidate, _)| candidate == code)
        .map(|(_, status)| *status)
        .collect();
    actual.sort_unstable();
    actual.dedup();
    (actual != [status])
        .then(|| format!("problem code `{code}` expected HTTP {status} (now: {actual:?})"))
}

fn sandbox_emitter_violations(released: &Value, source: &str) -> Vec<String> {
    let compact = compact(source);
    let arms = compact
        .split_once("implSandboxError{")
        .and_then(|(_, body)| body.split_once("pubfncode(&self)->&'staticstr{matchself{"))
        .and_then(|(_, body)| body.split_once("}}"))
        .map_or("", |(arms, _)| arms);
    released
        .as_object()
        .unwrap()
        .iter()
        .filter_map(|(variant, code)| {
            let actual = arms
                .split_once(&format!("SandboxError::{variant}"))
                .and_then(|(_, tail)| tail.split_once("=>"))
                .and_then(|(_, literal)| literal_after(literal));
            (actual.as_deref() != code.as_str())
                .then(|| format!("SandboxError::{variant} must emit {code}, found {actual:?}"))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The corpus.

#[test]
fn run_frame_types_are_still_defined() {
    let corpus = wire("run-frames.json");
    let types = &corpus["frameTypes"];
    let mut violations = vocabulary_violations(types);
    for kind in strings(&types["values"]) {
        if serde_json::from_value::<AiRunEventType>(Value::String(kind.clone())).is_err() {
            violations.push(format!("AiRunEventType no longer accepts `{kind}`"));
        }
    }
    violations.extend(vocabulary_violations(&corpus["sseControlEvents"]));
    assert_none(violations);
}

#[test]
fn run_frame_shapes_are_still_defined() {
    let corpus = wire("run-frames.json");
    let frames = corpus["frames"].as_object().unwrap();
    let types = strings(&corpus["frameTypes"]["values"]);
    assert_eq!(
        frames.keys().cloned().collect::<Vec<_>>().len(),
        types.len(),
        "every released frame type has a released shape"
    );
    assert_none(frame_violations(
        &corpus["frames"],
        &schemas()["AiRunEventSchema"],
    ));
}

#[test]
fn shared_shapes_are_still_defined() {
    let corpus = wire("shapes.json");
    let mut violations = Vec::new();
    for (name, shape) in corpus["schemas"].as_object().unwrap() {
        match schemas().get(name) {
            Some(schema) => violations.extend(shape_violations(name, shape, &flatten(schema))),
            None => violations.push(format!("schema `{name}`: removed")),
        }
    }
    assert_none(violations);
}

#[test]
fn warning_codes_are_still_documented() {
    assert_none(corpus_violations("warning-codes.json"));
}

#[test]
fn error_codes_are_still_defined() {
    let mut violations = corpus_violations("error-codes.json");
    for phase in strings(&wire("error-codes.json")["vocabularies"][0]["values"]) {
        if serde_json::from_value::<AiToolErrorPhase>(Value::String(phase.clone())).is_err() {
            violations.push(format!("AiToolErrorPhase no longer accepts `{phase}`"));
        }
    }
    let corpus = wire("error-codes.json");
    let problems = &corpus["problemCodes"];
    let owner = problems["rust"]["problemIn"].as_str().unwrap();
    let mut pairs = problem_pairs(&crate_source(owner));
    pairs.extend(mcp_configuration_problem_pairs(&crate_file(
        "http/src/desktop/mcp_configuration.rs",
    )));
    pairs.extend(managed_input_problem_pairs(&crate_file(
        "http/src/desktop/error.rs",
    )));
    for (code, status) in problems["values"].as_object().unwrap() {
        violations.extend(problem_status_violation(
            code,
            status.as_u64().unwrap(),
            &pairs,
        ));
    }
    violations.extend(sandbox_emitter_violations(
        &corpus["sandboxEmitter"],
        &crate_file("workspaces/src/error.rs"),
    ));
    assert_none(violations);
}

#[test]
fn tool_names_are_still_defined() {
    assert_none(corpus_violations("tool-names.json"));
}

#[test]
fn task_kinds_are_still_defined() {
    assert_none(corpus_violations("task-kinds.json"));
}

// ---------------------------------------------------------------------------
// The checks themselves: a removal or rename must be reported.

#[test]
fn removing_or_renaming_a_frame_is_reported() {
    let corpus = wire("run-frames.json");
    let mut union = schemas()["AiRunEventSchema"].clone();
    let arms = union["anyOf"].as_array_mut().unwrap();
    arms.retain(|arm| arm["properties"]["type"]["const"] != "run.waiting");
    let delta = arms
        .iter_mut()
        .find(|arm| arm["properties"]["type"]["const"] == "run.message.delta")
        .unwrap();
    let data = delta["properties"]["data"]["properties"]
        .as_object_mut()
        .unwrap();
    let field = data.remove("delta").unwrap();
    data.insert("text".into(), field);
    let violations = frame_violations(&corpus["frames"], &union);
    assert!(violations.contains(&"frame `run.waiting`: removed".to_owned()));
    assert!(
        violations
            .iter()
            .any(|v| v.starts_with("run.message.delta data.delta: removed")),
        "{violations:?}"
    );
}

#[test]
fn optionality_changes_and_removed_enum_members_are_reported() {
    assert!(shape_violation("a", "string", Some("string?")).is_some());
    assert!(shape_violation("a", "string?", Some("string")).is_some());
    assert!(shape_violation("a", "string", Some("number")).is_some());
    assert!(shape_violation("a", "enum:x|y", Some("enum:x")).is_some());
    assert!(shape_violation("a", "enum:x|y?", Some("enum:x|y")).is_some());
    assert!(shape_violation("a", "enum:x|y", Some("enum:x|y|z")).is_none());
    assert!(shape_violation("a", "string?", Some("string?")).is_none());
}

#[test]
fn union_arm_changes_and_required_additions_are_rejected() {
    let name = "TaskEventEnvelopeSchema";
    let released = &wire("shapes.json")["schemas"][name];
    let mut current = schemas()[name].clone();
    current["properties"]["usage"]["properties"]["promptTokens"]["anyOf"]
        .as_array_mut()
        .unwrap()
        .reverse();
    current["properties"]["optional"] = serde_json::json!({
        "type": "object", "properties": { "inner": { "type": "string" } },
        "required": ["inner"],
    });
    assert_none(shape_violations(name, released, &flatten(&current)));

    current["properties"]["usage"]["properties"]["promptTokens"]["anyOf"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|arm| arm["type"] == "number")
        .unwrap()["type"] = Value::from("string");
    current["properties"]["added"] = serde_json::json!({ "type": "string" });
    current["required"]
        .as_array_mut()
        .unwrap()
        .push(Value::from("added"));
    let violations = shape_violations(name, released, &flatten(&current));
    assert_eq!(violations.len(), 2, "{violations:?}");
    assert!(
        violations
            .iter()
            .any(|v| v.starts_with("TaskEventEnvelopeSchema usage.promptTokens: was"))
    );
    assert!(violations.contains(&"TaskEventEnvelopeSchema added: newly required".to_owned()));
}

#[test]
fn const_resolution_follows_named_constants() {
    let source = r#"
        pub(crate) const RUN: &str = "sandbox_run";
        pub const NAMES: [&str; 2] = [defs::RUN, "other;name"];
        pub const ONE: &str = "chat.turn";
    "#;
    assert_eq!(
        resolve_const(source, "NAMES", 0).unwrap(),
        ["sandbox_run", "other;name"]
    );
    assert_eq!(resolve_const(source, "ONE", 0).unwrap(), ["chat.turn"]);
    assert!(resolve_const(source, "MISSING", 0).is_err());
}

#[test]
fn renamed_advisor_and_session_tools_are_rejected() {
    for (crate_name, const_name, tool) in [
        ("core", "ADVISOR_TOOL", "advisor"),
        ("runtime", "SESSION_SEARCH", "session_search"),
        ("runtime", "SESSION_READ", "session_read"),
    ] {
        let corpus = wire("tool-names.json");
        let row = corpus["vocabularies"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["rust"]["const"]["name"] == const_name)
            .unwrap();
        let released = strings(&row["values"]);
        assert_eq!(released, [tool]);
        let source = crate_source(crate_name);
        assert_eq!(resolve_const(&source, const_name, 0).unwrap(), released);
        let renamed = source.replace(&format!("\"{tool}\""), "\"renamed_tool\"");
        assert!(
            !resolve_const(&renamed, const_name, 0)
                .unwrap()
                .contains(&released[0])
        );
    }
}

#[test]
fn changed_sandbox_emitter_fails_even_with_unchanged_catalog() {
    let source = crate_file("workspaces/src/error.rs");
    let catalog = crate_file("core/src/failure_table_sandbox.rs");
    assert!(catalog.contains("\"sandbox_fenced\""));
    let corpus = wire("error-codes.json");
    let changed = source.replace("=> \"sandbox_fenced\"", "=> \"renamed_fenced\"");
    let violations = sandbox_emitter_violations(&corpus["sandboxEmitter"], &changed);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].starts_with("SandboxError::Fenced must emit"));
}

#[test]
fn every_occurrence_of_a_released_problem_code_must_preserve_its_status() {
    let pairs = problem_pairs(
        r#"
        Problem::new(413, "body_too_large", "declared body overflow");
        Problem::new(400, "body_too_large", "streamed body overflow");
    "#,
    );
    assert!(problem_status_violation("body_too_large", 413, &pairs).is_some());
    assert!(problem_status_violation("missing", 413, &pairs).is_some());
}

#[test]
fn mcp_computed_status_changes_are_reported() {
    let source = crate_file("http/src/desktop/mcp_configuration.rs");
    let changed = source.replace("(409, \"conflict\")", "(400, \"conflict\")");
    let pairs = mcp_configuration_problem_pairs(&changed);
    assert!(pairs.contains(&("conflict".to_owned(), 400)));
    assert!(problem_status_violation("conflict", 409, &pairs).is_some());

    let source = crate_file("http/src/desktop/error.rs");
    let changed = source.replace("Problem::new(400, code,", "Problem::new(409, code,");
    let pairs = managed_input_problem_pairs(&changed);
    assert!(pairs.contains(&("mcp_invalid_config".to_owned(), 409)));
    assert!(problem_status_violation("mcp_invalid_config", 400, &pairs).is_some());
}

#[test]
fn problem_pairs_read_explicit_and_host_statuses() {
    let source = r#"
        Problem::new(400, "invalid_request", "x");
        pub fn host(code: &str) -> Self {
            let status = match code {
                "not_found" => 404,
                "chat_busy"
                | "lease_lost" => 409,
                _ => 500,
            };
        }
        Problem::host("internal_error", "boom");
        Problem::host("chat_busy", "busy");
    "#;
    let pairs = problem_pairs(source);
    for expected in [
        ("invalid_request", 400),
        ("not_found", 404),
        ("chat_busy", 409),
        ("lease_lost", 409),
        ("internal_error", 500),
    ] {
        assert!(
            pairs.contains(&(expected.0.to_owned(), expected.1)),
            "{expected:?} in {pairs:?}"
        );
    }
    assert!(
        !pairs.contains(&("chat_busy".to_owned(), 500)),
        "a code with its own arm must not also get the default status: {pairs:?}"
    );
}
