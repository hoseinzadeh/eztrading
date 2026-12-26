//! Small helpers for reading replies and filling templates.
//! (The same conventions as the brokerage mapping in `core/broker/src/rest.rs`.)

use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// `a.b[0].c`: the value at a dotted path. An empty path or `$` is the value itself.
pub fn walk<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    let path = path.trim();
    if path.is_empty() || path == "$" {
        return Some(cur);
    }
    for seg in path.trim_start_matches("$.").split('.') {
        let (name, mut idxs) = match seg.find('[') {
            Some(i) => (&seg[..i], &seg[i..]),
            None => (seg, ""),
        };
        if !name.is_empty() {
            cur = cur.get(name)?;
        }
        while let Some(rest) = idxs.strip_prefix('[') {
            let end = rest.find(']')?;
            let i: usize = rest[..end].parse().ok()?;
            cur = cur.get(i)?;
            idxs = &rest[end + 1..];
        }
    }
    Some(cur)
}

/// `a.b|c.d`: the first alternative that is present and not null.
pub fn pick<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('|').filter_map(|alt| walk(v, alt)).find(|x| !x.is_null())
}

pub fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|x: &f64| x.is_finite())
}

pub fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub fn boolean(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "open" | "1" => Some(true),
            "false" | "no" | "closed" | "0" => Some(false),
            _ => None,
        },
        Value::Number(n) => n.as_f64().map(|x| x != 0.0),
        _ => None,
    }
}

/// An array at `path`; a lone object counts as a one-element list and
/// `null`/missing/"" as an empty one (some APIs do all three).
pub fn list_at(v: &Value, path: Option<&str>) -> Vec<Value> {
    let target = match path {
        Some(p) if !p.trim().is_empty() => pick(v, p),
        _ => Some(v),
    };
    match target {
        Some(Value::Array(a)) => a.clone(),
        Some(o @ Value::Object(_)) => vec![o.clone()],
        _ => Vec::new(),
    }
}

/// `path=value`, `path!=value` or `path~text` (contains, ignoring case): true when the
/// reply matches. A bare `path` means the field is present. Join several with `&`.
pub fn matches(v: &Value, cond: &str) -> bool {
    cond.split('&').all(|c| {
        let c = c.trim();
        if c.is_empty() {
            return true;
        }
        let b = c.as_bytes();
        let op = (0..b.len()).find_map(|i| match b[i] {
            b'!' if b.get(i + 1) == Some(&b'=') => Some((i, 2, '!')),
            b'~' => Some((i, 1, '~')),
            b'=' => Some((i, 1, '=')),
            _ => None,
        });
        let Some((i, len, op)) = op else { return pick(v, c).is_some() };
        let (path, want) = (c[..i].trim(), c[i + len..].trim());
        let got = pick(v, path).and_then(text);
        match op {
            '~' => got.map(|g| g.to_lowercase().contains(&want.to_lowercase())).unwrap_or(false),
            '!' => !got.map(|g| g.eq_ignore_ascii_case(want)).unwrap_or(false),
            _ => got.map(|g| g.eq_ignore_ascii_case(want)).unwrap_or(false),
        }
    })
}

/// Fills `{name}` placeholders. Unknown names are an error. `${NAME}` is a key
/// reference: it is filled from `vars["$NAME"]` when present and otherwise left as is.
pub fn render(template: &str, vars: &BTreeMap<&str, String>) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let Some(j) = after.find('}') else {
            return Err(format!("unclosed `{{` in `{template}`"));
        };
        let name = &after[..j];
        if out.ends_with('$') {
            match vars.get(format!("${name}").as_str()) {
                Some(v) => {
                    out.pop();
                    out.push_str(v);
                }
                None => {
                    out.push('{');
                    out.push_str(name);
                    out.push('}');
                }
            }
        } else {
            match vars.get(name) {
                Some(v) => out.push_str(v),
                None => return Err(format!("`{{{name}}}` is not available here (in `{template}`)")),
            }
        }
        rest = &after[j + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

pub fn render_value(v: &Value, vars: &BTreeMap<&str, String>) -> Result<Value, String> {
    Ok(match v {
        Value::String(s) => Value::String(render(s, vars)?),
        Value::Array(a) => Value::Array(a.iter().map(|x| render_value(x, vars)).collect::<Result<_, _>>()?),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| Ok((k.clone(), render_value(x, vars)?))).collect::<Result<Map<_, _>, String>>()?),
        other => other.clone(),
    })
}

/// Repeats every list item that mentions `{each_symbol}` once per symbol, with the symbol in it.
pub fn each_symbol(v: &Value, symbols: &[String]) -> Value {
    const MARK: &str = "{each_symbol}";
    fn mentions(v: &Value) -> bool {
        match v {
            Value::String(s) => s.contains(MARK),
            Value::Array(a) => a.iter().any(mentions),
            Value::Object(o) => o.values().any(mentions),
            _ => false,
        }
    }
    fn fill(v: &Value, symbol: &str) -> Value {
        match v {
            Value::String(s) => Value::String(s.replace(MARK, symbol)),
            Value::Array(a) => a.iter().map(|x| fill(x, symbol)).collect(),
            Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), fill(x, symbol))).collect()),
            other => other.clone(),
        }
    }
    match v {
        Value::Array(a) => a.iter().flat_map(|x| if mentions(x) { symbols.iter().map(|s| fill(x, s)).collect() } else { vec![x.clone()] }).collect(),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), each_symbol(x, symbols))).collect()),
        other => other.clone(),
    }
}

/// Percent-encoding for a URL component.
pub fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn paths_alternatives_and_conditions() {
        let v = json!({"a": {"b": [{"c": 1}, {"c": "2.5"}]}, "status": "error", "n": null});
        assert_eq!(walk(&v, "a.b[1].c"), Some(&json!("2.5")));
        assert_eq!(pick(&v, "n|a.b[0].c"), Some(&json!(1)));
        assert_eq!(number(pick(&v, "a.b[1].c").unwrap()), Some(2.5));
        assert!(matches(&v, "status=error"));
        assert!(matches(&v, "status=ERROR&a"));
        assert!(!matches(&v, "status!=error"));
        assert!(!matches(&v, "missing=x"));
        assert_eq!(list_at(&json!({"x": {"k": 1}}), Some("x")).len(), 1);
        assert!(list_at(&json!({"x": null}), Some("x")).is_empty());
    }

    #[test]
    fn templates() {
        let vars = BTreeMap::from([("symbol", "AAPL".to_owned())]);
        assert_eq!(render("/q/{symbol}", &vars).unwrap(), "/q/AAPL");
        assert!(render("{nope}", &vars).is_err());
        assert_eq!(encode("BTC/USD"), "BTC%2FUSD");
        let two = ["A".to_owned(), "B".to_owned()];
        assert_eq!(each_symbol(&json!({"op": "sub", "args": [{"ch": "t:{each_symbol}"}, "x"]}), &two), json!({"op": "sub", "args": [{"ch": "t:A"}, {"ch": "t:B"}, "x"]}));
    }
}
