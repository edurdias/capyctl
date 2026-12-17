//! Edit only the requested field. Validate the result against a structural
//! edit before writing. Unsupported YAML constructs are refused, not flattened.
use super::{
    storage::{unsafe_file, Image},
    Result,
};
use serde_json::{json, value::RawValue, Value};
use std::{collections::BTreeMap, path::Path};

pub struct Document {
    pub file: Image,
    pub value: Value,
    text: String,
    yaml: bool,
}
impl Document {
    pub fn read(path: &Path, yaml: bool) -> Result<Self> {
        let file = Image::read(path, false)?;
        let text = match &file.bytes {
            Some(b) => std::str::from_utf8(b).map_err(|_| unsafe_file(path))?,
            None => "{}",
        }
        .to_owned();
        let value = parse(&text, yaml)
            .filter(Value::is_object)
            .ok_or_else(|| unsafe_file(path))?;
        Ok(Self {
            file,
            value,
            text,
            yaml,
        })
    }
    pub fn set(&mut self, path: &[&str], value: Option<&Value>) -> Result<()> {
        let fail = || unsafe_file(&self.file.path);
        let mut node = &mut self.value;
        for key in &path[..path.len() - 1] {
            let map = node.as_object_mut().ok_or_else(fail)?;
            if value.is_none() && !map.contains_key(*key) {
                return Ok(());
            }
            node = map.entry(*key).or_insert_with(|| json!({}));
        }
        let map = node.as_object_mut().ok_or_else(fail)?;
        let key = *path.last().unwrap();
        if map.get(key) == value {
            return Ok(());
        }
        match value {
            None => {
                map.remove(key);
            }
            Some(v) => {
                map.insert(key.into(), v.clone());
            }
        }
        let text = if self.yaml && (self.file.bytes.is_none() || self.text.trim() == "{}") {
            Some(keystone_config::yaml_emit::to_block_yaml(&self.value))
        } else if self.text.trim_start().starts_with('{') {
            json_edit(&self.text, path, value)
        } else {
            yaml_edit(&self.text, path, value, 0)
        }
        .ok_or_else(fail)?;
        if parse(&text, self.yaml).as_ref() != Some(&self.value) {
            return Err(fail());
        }
        self.text = text;
        Ok(())
    }
    pub fn bytes(&self) -> &[u8] {
        self.text.as_bytes()
    }
}
fn parse(text: &str, yaml: bool) -> Option<Value> {
    // Reject duplicate keys before a map could discard either value, with a
    // depth bound also for the parser and destructor of untrusted YAML.
    if yaml
        && text
            .lines()
            .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
    {
        return Some(json!({}));
    }
    let strict = keystone_config::strict_yaml::build_bounded_value(text, 64).ok()?;
    if yaml {
        Some(strict)
    } else {
        serde_json::from_str(text).ok()
    }
}
fn nested(path: &[&str], value: &Value) -> Value {
    path.iter()
        .rev()
        .fold(value.clone(), |v, k| json!({(*k): v}))
}
fn json_edit(text: &str, path: &[&str], value: Option<&Value>) -> Option<String> {
    let map = serde_json::from_str::<BTreeMap<String, &RawValue>>(text).ok()?;
    let mut out = text.to_owned();
    if let Some(raw) = map.get(path[0]) {
        let start = raw.get().as_ptr() as usize - text.as_ptr() as usize;
        let end = start + raw.get().len();
        if path.len() > 1 {
            out.replace_range(start..end, &json_edit(raw.get(), &path[1..], value)?);
        } else if let Some(v) = value {
            out.replace_range(start..end, &serde_json::to_string_pretty(v).ok()?);
        } else {
            let prev_end = map
                .values()
                .map(|r| r.get().as_ptr() as usize - text.as_ptr() as usize + r.get().len())
                .filter(|p| *p <= start)
                .max();
            let from = prev_end.unwrap_or(text.find('{')? + 1);
            let to = if prev_end.is_none() && map.len() > 1 {
                end + text[end..].find(',')? + 1
            } else {
                end
            };
            out.replace_range(from..to, "");
        }
    } else if let Some(v) = value {
        let pos = text[..text.rfind('}')?].trim_end().len();
        let entry = nested(&path[1..], v);
        let comma = if map.is_empty() { "" } else { "," };
        let line = serde_json::to_string_pretty(&entry)
            .ok()?
            .replace('\n', "\n  ");
        out.insert_str(pos, &format!("{comma}\n  \"{}\": {line}", path[0]));
        if map.is_empty() {
            out.insert(out.rfind('}')?, '\n');
        }
    }
    Some(out)
}
// Plain block keys cover the documented omp files. Keep the surrounding
// bytes (including comments). If the edited block has comments or relies
// on a YAML tag/anchor, decline rather than silently discard them.
fn block_field(key: &str, value: &Value, indent: usize) -> String {
    let yaml = keystone_config::yaml_emit::to_block_yaml(&json!({(key):value}));
    let mut out = String::new();
    for line in yaml.lines() {
        out.push_str(&format!("{:indent$}{line}\n", ""));
    }
    out
}
fn yaml_edit(text: &str, path: &[&str], value: Option<&Value>, indent: usize) -> Option<String> {
    let mut offset = 0;
    let mut found = None;
    let mut end = text.len();
    for line in text.split_inclusive('\n') {
        let body = line.trim_start_matches(' ');
        let depth = line.len() - body.len();
        if !body.trim().is_empty() && !body.starts_with('#') && depth <= indent {
            if found.is_some() {
                end = offset;
                break;
            }
            if depth == indent && body.split_once(':').is_some_and(|(k, _)| k == path[0]) {
                found = Some((offset, offset + line.len()));
            }
        }
        offset += line.len();
    }
    let mut out = text.to_owned();
    // Blank lines and comments preceding a sibling belong to the surrounding
    // document, not to the entry we own. Do not consume them on replacement.
    if let Some((_, first_end)) = found {
        while end > first_end {
            let prefix = text[..end].strip_suffix('\n').unwrap_or(&text[..end]);
            let line = prefix.rsplit_once('\n').map_or(prefix, |(_, s)| s);
            if !line.trim().is_empty() && !line.trim_start().starts_with('#') {
                break;
            }
            end = prefix.len() - line.len();
        }
    }
    if let Some((start, child)) = found {
        let header_tail = text[start..child].split_once(':')?.1.trim();
        let block_header = header_tail.is_empty() || header_tail.starts_with('#');
        if path.len() > 1 && block_header {
            let block = &text[child..end];
            let depth = block
                .lines()
                .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
                .map_or(indent + 2, |l| l.len() - l.trim_start_matches(' ').len());
            if depth <= indent {
                return None;
            }
            let updated = yaml_edit(block, &path[1..], value, depth)?;
            if updated
                .lines()
                .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
            {
                out.replace_range(
                    start..end,
                    &format!(
                        "{:indent$}{}: {{}}{}\n{updated}",
                        "",
                        path[0],
                        if header_tail.is_empty() {
                            String::new()
                        } else {
                            format!(" {header_tail}")
                        }
                    ),
                );
            } else {
                out.replace_range(child..end, &updated);
            }
        } else {
            // An inline heading comment and the notes immediately under it
            // introduce the entry; retain them even when the entry is removed.
            let leading = if block_header {
                text[child..end]
                    .split_inclusive('\n')
                    .take_while(|l| l.trim().is_empty() || l.trim_start().starts_with('#'))
                    .map(str::len)
                    .sum()
            } else {
                0
            };
            let content = if block_header { child + leading } else { start };
            if value.is_some()
                && text[content..end].lines().any(|l| {
                    // The emitter quotes strings as JSON; a literal '#',
                    // ' &' or ' !' in a route or key path is not syntax.
                    let scalar = l.split_once(':').map_or(l, |(_, v)| v).trim();
                    (l.contains('#') || l.contains(" &") || l.contains(" !"))
                        && serde_json::from_str::<String>(scalar).is_err()
                })
            {
                return None;
            }
            // A flow mapping on this line: edit it only when it is also JSON.
            let replacement = if path.len() > 1 {
                let (_, tail) = text[start..end].split_once(':')?;
                Some(json_edit(tail.trim(), &path[1..], value)?)
            } else {
                let mut replacement =
                    value.map_or_else(String::new, |v| block_field(path[0], v, indent));
                if block_header {
                    let mut notes = String::new();
                    if !header_tail.is_empty() {
                        notes.push_str(&format!("{:indent$}{header_tail}\n", ""));
                    }
                    notes.push_str(&text[child..content]);
                    replacement.insert_str(0, &notes);
                }
                out.replace_range(start..end, &replacement);
                return Some(out);
            };
            let line = replacement
                .map_or_else(String::new, |v| format!("{:indent$}{}: {v}\n", "", path[0]));
            out.replace_range(start..end, &line);
        }
    } else if let Some(v) = value {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&block_field(path[0], &nested(&path[1..], v), indent));
    }
    Some(out)
}
