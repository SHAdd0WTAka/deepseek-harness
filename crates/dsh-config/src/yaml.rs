//! Small dependency-free YAML subset parser and serializer for profile
//! patches, settings, and plugin configuration.
//!
//! Supported: block mappings/sequences, nested indentation, flow sequences and
//! mappings, single/double quoted scalars, plain scalars, comments, `!!js`
//! expressions, and `>`/`|` block scalars with chomping.

use serde_json::{Map, Number, Value, json};

#[derive(Debug, Clone, PartialEq)]
enum Line {
    Blank,
    Content { indent: usize, text: String, lineno: usize },
}

pub fn parse_yaml(input: &str) -> Result<Value, String> {
    let mut lines = Vec::new();
    for (idx, raw) in input.lines().enumerate() {
        let stripped = strip_comment(raw);
        let trimmed = stripped.trim_end();
        if trimmed.trim().is_empty() || trimmed.trim_start().starts_with("---") {
            lines.push(Line::Blank);
            continue;
        }
        let indent = trimmed.len() - trimmed.trim_start_matches(' ').len();
        if trimmed.contains('\t') && &trimmed[..indent] != trimmed[..indent].trim_start_matches('\t') {
            return Err(format!("line {}: tabs are not allowed for indentation", idx + 1));
        }
        lines.push(Line::Content {
            indent,
            text: trimmed[indent..].to_string(),
            lineno: idx + 1,
        });
    }
    let mut pos = 0usize;
    skip_blank(&lines, &mut pos);
    if pos >= lines.len() {
        return Ok(Value::Null);
    }
    let first_indent = match &lines[pos] {
        Line::Content { indent, .. } => *indent,
        _ => 0,
    };
    let value = parse_block(&lines, &mut pos, first_indent)?;
    Ok(value)
}

fn skip_blank(lines: &[Line], pos: &mut usize) {
    while *pos < lines.len() {
        if matches!(lines[*pos], Line::Blank) {
            *pos += 1;
        } else {
            break;
        }
    }
}

fn strip_comment(line: &str) -> String {
    let mut out = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let chars: Vec<char> = line.chars().collect();
    for (i, ch) in chars.iter().enumerate() {
        if escaped {
            out.push(*ch);
            escaped = false;
            continue;
        }
        if in_double && *ch == '\\' {
            out.push(*ch);
            escaped = true;
            continue;
        }
        if *ch == '\'' && !in_double {
            in_single = !in_single;
            out.push(*ch);
            continue;
        }
        if *ch == '"' && !in_single {
            in_double = !in_double;
            out.push(*ch);
            continue;
        }
        if *ch == '#' && !in_single && !in_double {
            let prev_space = i == 0 || chars[i - 1].is_whitespace();
            if prev_space {
                break;
            }
        }
        out.push(*ch);
    }
    out.to_string()
}

fn parse_block(lines: &[Line], pos: &mut usize, indent: usize) -> Result<Value, String> {
    skip_blank(lines, pos);
    if *pos >= lines.len() {
        return Ok(Value::Null);
    }
    let (line_indent, text) = match &lines[*pos] {
        Line::Content { indent, text, .. } => (*indent, text.clone()),
        Line::Blank => return Ok(Value::Null),
    };
    if line_indent < indent {
        return Ok(Value::Null);
    }
    if text == "-" || text.starts_with("- ") {
        parse_seq(lines, pos, line_indent)
    } else if split_mapping(text.clone()).is_some() {
        parse_map(lines, pos, line_indent)
    } else {
        *pos += 1;
        parse_scalar(&text)
    }
}

fn parse_seq(lines: &[Line], pos: &mut usize, indent: usize) -> Result<Value, String> {
    let mut items = Vec::new();
    loop {
        skip_blank(lines, pos);
        if *pos >= lines.len() {
            break;
        }
        let (cur_indent, text, lineno) = match &lines[*pos] {
            Line::Content { indent, text, lineno } => (*indent, text.clone(), *lineno),
            Line::Blank => break,
        };
        if cur_indent < indent {
            break;
        }
        if cur_indent != indent || !(text == "-" || text.starts_with("- ")) {
            break;
        }
        let rest = if text == "-" { "".to_string() } else { text[2..].trim_start().to_string() };
        *pos += 1;
        if rest.is_empty() {
            skip_blank(lines, pos);
            let child_indent = match lines.get(*pos) {
                Some(Line::Content { indent, .. }) if *indent > cur_indent => Some(*indent),
                _ => None,
            };
            if let Some(ci) = child_indent {
                items.push(parse_block(lines, pos, ci)?);
            } else {
                items.push(Value::Null);
            }
            continue;
        }
        // Sequence item containing an inline mapping start: `- id: foo` with
        // continuation lines at `cur_indent + 2`.
        if let Some((key, val_part)) = split_mapping(rest.clone()) {
            let mut map = Map::new();
            let entry_indent = cur_indent + 2;
            let value = if val_part.trim().is_empty() {
                skip_blank(lines, pos);
                match lines.get(*pos) {
                    Some(Line::Content { indent: i, .. }) if *i > cur_indent => {
                        let child = *i;
                        // Nested block for this key (could be seq starting at same item indent+2)
                        if *i == entry_indent && matches!(lines[*pos], Line::Content { ref text, .. } if text.starts_with("- ") || text == "-") {
                            parse_seq(lines, pos, *i)?
                        } else {
                            parse_block(lines, pos, child)?
                        }
                    }
                    Some(Line::Content { indent: i, .. }) if *i == entry_indent => parse_block(lines, pos, *i)?,
                    _ => Value::Null,
                }
            } else if is_block_scalar(&val_part) {
                let s = parse_block_scalar(lines, pos, cur_indent, &val_part)?;
                Value::String(s)
            } else {
                parse_scalar(&val_part).map_err(|e| format!("line {}: {}", lineno, e))?
            };
            map.insert(key, value);
            // Continue parsing mapping keys belonging to this item.
            parse_map_into(lines, pos, entry_indent, &mut map)?;
            items.push(Value::Object(map));
        } else if is_block_scalar(&rest) {
            let s = parse_block_scalar(lines, pos, cur_indent, &rest)?;
            items.push(Value::String(s));
        } else {
            items.push(parse_scalar(&rest).map_err(|e| format!("line {}: {}", lineno, e))?);
        }
    }
    Ok(Value::Array(items))
}

fn parse_map(lines: &[Line], pos: &mut usize, indent: usize) -> Result<Value, String> {
    let mut map = Map::new();
    parse_map_into(lines, pos, indent, &mut map)?;
    Ok(Value::Object(map))
}

fn parse_map_into(
    lines: &[Line],
    pos: &mut usize,
    indent: usize,
    map: &mut Map<String, Value>,
) -> Result<(), String> {
    loop {
        skip_blank(lines, pos);
        if *pos >= lines.len() {
            break;
        }
        let (cur_indent, text, lineno) = match &lines[*pos] {
            Line::Content { indent, text, lineno } => (*indent, text.clone(), *lineno),
            Line::Blank => break,
        };
        if cur_indent < indent {
            break;
        }
        if cur_indent > indent {
            return Err(format!("line {}: unexpected indentation", lineno));
        }
        if text == "-" || text.starts_with("- ") {
            break;
        }
        let Some((key, val_part)) = split_mapping(text) else {
            return Err(format!("line {}: expected `key: value`", lineno));
        };
        *pos += 1;
        let value = if val_part.trim().is_empty() {
            skip_blank(lines, pos);
            match lines.get(*pos) {
                Some(Line::Content { indent: i, .. }) if *i > cur_indent => {
                    let child_indent = *i;
                    parse_block(lines, pos, child_indent)?
                }
                Some(Line::Content { indent: i, text: t, .. })
                    if *i == cur_indent && (t.starts_with("- ") || t == "-") =>
                {
                    // YAML allows a sequence at the same indentation as its key.
                    let _ = i;
                    parse_seq(lines, pos, cur_indent)?
                }
                _ => Value::Null,
            }
        } else if is_block_scalar(&val_part) {
            let s = parse_block_scalar(lines, pos, cur_indent, &val_part)?;
            Value::String(s)
        } else {
            parse_scalar(&val_part).map_err(|e| format!("line {}: {}", lineno, e))?
        };
        map.insert(key, value);
    }
    Ok(())
}

fn split_mapping(text: String) -> Option<(String, String)> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let chars: Vec<char> = text.chars().collect();
    for (i, ch) in chars.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double && *ch == '\\' {
            escaped = true;
            continue;
        }
        if *ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if *ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if *ch == ':' && !in_single && !in_double {
            let next_ok = i + 1 >= chars.len() || chars[i + 1].is_whitespace();
            if next_ok {
                let key_raw: String = chars[..i].iter().collect();
                let key = unquote(key_raw.trim()).unwrap_or_else(|| key_raw.trim().to_string());
                let rest: String = chars[i + 1..].iter().collect();
                return Some((key, rest.trim().to_string()));
            }
        }
    }
    None
}

fn is_block_scalar(s: &str) -> bool {
    let t = s.trim();
    t == ">" || t == ">-" || t == ">+" || t == "|" || t == "|-" || t == "|+"
}

fn parse_block_scalar(
    lines: &[Line],
    pos: &mut usize,
    parent_indent: usize,
    indicator: &str,
) -> Result<String, String> {
    let folded = indicator.starts_with('>');
    let chomp = if indicator.ends_with('-') {
        "strip"
    } else if indicator.ends_with('+') {
        "keep"
    } else {
        "clip"
    };
    let mut content_lines: Vec<(usize, String)> = Vec::new();
    // Preserve blank lines inside the block scalar by scanning raw-like lines.
    let mut block_indent: Option<usize> = None;
    while *pos < lines.len() {
        match &lines[*pos] {
            Line::Blank => {
                content_lines.push((usize::MAX, String::new()));
                *pos += 1;
            }
            Line::Content { indent, .. } => {
                if *indent <= parent_indent {
                    break;
                }
                if block_indent.is_none() {
                    block_indent = Some(*indent);
                }
                let bi = block_indent.unwrap();
                if *indent < bi {
                    break;
                }
                // Reconstruct text with preserved leading spaces beyond indent.
                let extra = *indent - bi;
                let t = match &lines[*pos] {
                    Line::Content { text, .. } => format!("{}{}", " ".repeat(extra), text),
                    _ => unreachable!(),
                };
                content_lines.push((*indent, t));
                *pos += 1;
            }
        }
    }
    // Trim trailing blank placeholders.
    while matches!(content_lines.last(), Some((i, _)) if *i == usize::MAX) {
        content_lines.pop();
        if *pos > 0 {
            // Blank lines are consumed; leave them consumed.
        }
    }
    let texts: Vec<String> = content_lines
        .into_iter()
        .map(|(_, t)| t)
        .collect();
    let mut out = if folded {
        let mut s = String::new();
        for (i, line) in texts.iter().enumerate() {
            if i > 0 {
                let prev_blank = texts[i - 1].is_empty();
                if line.is_empty() || prev_blank {
                    s.push('\n');
                } else {
                    s.push(' ');
                }
            }
            s.push_str(line);
        }
        s
    } else {
        texts.join("\n")
    };
    match chomp {
        "strip" => {
            while out.ends_with('\n') {
                out.pop();
            }
        }
        "clip" => {
            while out.ends_with('\n') {
                out.pop();
            }
            out.push('\n');
        }
        _ => out.push('\n'),
    }
    Ok(out)
}

fn parse_scalar(raw: &str) -> Result<Value, String> {
    let t = raw.trim();
    if t.is_empty() || t == "~" || t == "null" || t == "Null" || t == "NULL" {
        return Ok(Value::Null);
    }
    if let Some(rest) = t.strip_prefix("!!js") {
        let expr = rest.trim();
        return Ok(json!({"$js": expr}));
    }
    if let Some(rest) = t.strip_prefix("!!str") {
        return Ok(Value::String(unquote(rest.trim()).unwrap_or_else(|| rest.trim().to_string())));
    }
    if t == "true" || t == "True" || t == "TRUE" {
        return Ok(Value::Bool(true));
    }
    if t == "false" || t == "False" || t == "FALSE" {
        return Ok(Value::Bool(false));
    }
    if t.starts_with('[') && t.ends_with(']') {
        return parse_flow_seq(&t[1..t.len() - 1]);
    }
    if t.starts_with('{') && t.ends_with('}') {
        return parse_flow_map(&t[1..t.len() - 1]);
    }
    if (t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')) {
        if let Some(s) = unquote(t) {
            return Ok(Value::String(s));
        }
    }
    if let Ok(i) = t.parse::<i64>() {
        return Ok(Value::Number(Number::from(i)));
    }
    if let Ok(f) = t.parse::<f64>() {
        if f.is_finite() && (t.contains('.') || t.contains('e') || t.contains('E')) {
            if let Some(n) = Number::from_f64(f) {
                return Ok(Value::Number(n));
            }
        }
    }
    Ok(Value::String(t.to_string()))
}

fn unquote(t: &str) -> Option<String> {
    if t.len() < 2 {
        return None;
    }
    if t.starts_with('\'') && t.ends_with('\'') {
        return Some(t[1..t.len() - 1].replace("''", "'"));
    }
    if t.starts_with('"') && t.ends_with('"') {
        let inner = &t[1..t.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return Some(out);
    }
    None
}

fn split_flow(inner: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            current.push(ch);
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            current.push(ch);
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            current.push(ch);
            continue;
        }
        if !in_single && !in_double {
            match ch {
                '[' | '{' => depth += 1,
                ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    parts.push(current.trim().to_string());
                    current.clear();
                    continue;
                }
                _ => {}
            }
        }
        current.push(ch);
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }
    parts
}

fn parse_flow_seq(inner: &str) -> Result<Value, String> {
    let mut items = Vec::new();
    for part in split_flow(inner) {
        if part.is_empty() {
            continue;
        }
        items.push(parse_scalar(&part)?);
    }
    Ok(Value::Array(items))
}

fn parse_flow_map(inner: &str) -> Result<Value, String> {
    let mut map = Map::new();
    for part in split_flow(inner) {
        if part.is_empty() {
            continue;
        }
        let Some((k, v)) = split_mapping(part.clone()) else {
            return Err(format!("invalid flow mapping entry: {}", part));
        };
        let value = if v.trim().is_empty() {
            Value::Null
        } else {
            parse_scalar(&v)?
        };
        map.insert(k, value);
    }
    Ok(Value::Object(map))
}

/// Serialize a JSON value as block YAML.
pub fn to_yaml(value: &Value) -> String {
    let mut out = String::new();
    match value {
        Value::Object(map) if !map.is_empty() => {
            write_map(map, 0, &mut out);
        }
        Value::Array(items) if !items.is_empty() => {
            write_seq(items, 0, &mut out);
        }
        other => {
            out.push_str(&scalar_to_yaml(other));
            out.push('\n');
        }
    }
    out
}

fn write_map(map: &Map<String, Value>, indent: usize, out: &mut String) {
    for (k, v) in map {
        out.push_str(&" ".repeat(indent));
        out.push_str(&yaml_key(k));
        out.push(':');
        match v {
            Value::Object(m) if !m.is_empty() => {
                out.push('\n');
                write_map(m, indent + 2, out);
            }
            Value::Array(items) if !items.is_empty() => {
                out.push('\n');
                write_seq(items, indent + 2, out);
            }
            other => {
                out.push(' ');
                out.push_str(&scalar_to_yaml(other));
                out.push('\n');
            }
        }
    }
}

fn write_seq(items: &[Value], indent: usize, out: &mut String) {
    for item in items {
        out.push_str(&" ".repeat(indent));
        match item {
            Value::Object(m) if !m.is_empty() => {
                let mut first = true;
                for (k, v) in m {
                    if first {
                        out.push_str("- ");
                        first = false;
                    } else {
                        out.push_str(&" ".repeat(indent + 2));
                    }
                    out.push_str(&yaml_key(k));
                    out.push(':');
                    match v {
                        Value::Object(n) if !n.is_empty() => {
                            out.push('\n');
                            write_map(n, indent + 4, out);
                        }
                        Value::Array(n) if !n.is_empty() => {
                            out.push('\n');
                            write_seq(n, indent + 4, out);
                        }
                        other => {
                            out.push(' ');
                            out.push_str(&scalar_to_yaml(other));
                            out.push('\n');
                        }
                    }
                }
            }
            Value::Array(n) if !n.is_empty() => {
                out.push_str("-\n");
                write_seq(n, indent + 2, out);
            }
            other => {
                out.push_str("- ");
                out.push_str(&scalar_to_yaml(other));
                out.push('\n');
            }
        }
    }
}

fn yaml_key(k: &str) -> String {
    if k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.') {
        k.to_string()
    } else {
        format!("\"{}\"", k.replace('"', "\\\""))
    }
}

fn scalar_to_yaml(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            if s.contains('\n') && !s.contains("  ") {
                format!("|-\n{}", s.lines().map(|l| format!("  {}", l)).collect::<Vec<_>>().join("\n"))
            } else if s.is_empty()
                || s.parse::<f64>().is_ok()
                || matches!(s.as_str(), "true" | "false" | "null" | "~")
                || s.contains(": ")
                || s.contains('#')
                || s.starts_with(['[', '{', '*', '&', '!', '|', '>', '@', '`', '-'])
            {
                format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n"))
            } else {
                s.clone()
            }
        }
        Value::Array(a) => {
            if a.is_empty() {
                "[]".into()
            } else {
                format!(
                    "[{}]",
                    a.iter().map(scalar_to_yaml).collect::<Vec<_>>().join(", ")
                )
            }
        }
        Value::Object(m) => {
            if m.is_empty() {
                "{}".into()
            } else {
                format!(
                    "{{{}}}",
                    m.iter()
                        .map(|(k, v)| format!("{}: {}", yaml_key(k), scalar_to_yaml(v)))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_patch_list() {
        let src = r#"
# comment
- id: system-prompt
  config:
    personaPrefix: >-
      You are a coding agent
      powered by the {{model}} model.
- insert:
    - id: headless-startup
      name: '@deepseek-ai/dsh-headless/startup'
    - id: hmr
      disabled: true
- id: sandbox-policy
  config:
    mode: "workspace-write"
    roots: ['/a', '/b']
    count: 3
"#;
        let v = parse_yaml(src).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["id"], "system-prompt");
        assert_eq!(
            arr[0]["config"]["personaPrefix"],
            "You are a coding agent powered by the {{model}} model."
        );
        assert_eq!(arr[1]["insert"][0]["id"], "headless-startup");
        assert_eq!(arr[1]["insert"][1]["disabled"], true);
        assert_eq!(arr[2]["config"]["roots"][1], "/b");
        assert_eq!(arr[2]["config"]["count"], 3);
    }

    #[test]
    fn roundtrips_yaml() {
        let v = json!({"a": 1, "b": ["x", "y"], "c": {"d": true}});
        let text = to_yaml(&v);
        let parsed = parse_yaml(&text).unwrap();
        assert_eq!(v, parsed);
    }
}
