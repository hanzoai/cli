//! Json as a tree whose containers fold.

use crate::doc::Page;
use crate::error::{Error, Result};
use crate::limit;
use crate::plain::cut;
use crate::text::{Line, DIM};
use ratatui::style::{Color, Style};
use std::collections::HashSet;

/// A parsed value that keeps object keys in document order. `serde_json::Value` sorts them unless
/// the `preserve_order` feature is on, and that feature is global to the build.
enum Json {
    Null,
    Bool(bool),
    Number(String),
    Str(String),
    Object(Vec<(String, Json)>),
    Array(Vec<Json>),
}

impl<'de> serde::Deserialize<'de> for Json {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Reader;
        impl<'de> serde::de::Visitor<'de> for Reader {
            type Value = Json;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a json value")
            }
            fn visit_unit<E>(self) -> std::result::Result<Json, E> {
                Ok(Json::Null)
            }
            fn visit_bool<E>(self, b: bool) -> std::result::Result<Json, E> {
                Ok(Json::Bool(b))
            }
            fn visit_i64<E>(self, n: i64) -> std::result::Result<Json, E> {
                Ok(Json::Number(n.to_string()))
            }
            fn visit_u64<E>(self, n: u64) -> std::result::Result<Json, E> {
                Ok(Json::Number(n.to_string()))
            }
            fn visit_f64<E>(self, f: f64) -> std::result::Result<Json, E> {
                let n = serde_json::Number::from_f64(f).map_or_else(|| f.to_string(), |n| n.to_string());
                Ok(Json::Number(n))
            }
            fn visit_str<E>(self, s: &str) -> std::result::Result<Json, E> {
                Ok(Json::Str(s.to_string()))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut a: A) -> std::result::Result<Json, A::Error> {
                let mut items = Vec::new();
                while let Some(v) = a.next_element()? {
                    items.push(v);
                }
                Ok(Json::Array(items))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut m: A) -> std::result::Result<Json, A::Error> {
                let mut entries = Vec::new();
                while let Some(kv) = m.next_entry::<String, Json>()? {
                    entries.push(kv);
                }
                Ok(Json::Object(entries))
            }
        }
        d.deserialize_any(Reader)
    }
}

pub struct Tree {
    nodes: Vec<Node>,
    cut: bool,
}

struct Node {
    depth: usize,
    key: Option<String>,
    value: Val,
    /// Index of the last node below this one; its own index for a leaf.
    end: usize,
}

enum Val {
    Null,
    Bool(bool),
    Number(String),
    Str(String),
    Object(usize),
    Array(usize),
}

/// One visible row, and the node it shows.
pub struct Row {
    pub node: usize,
    pub line: Line,
}

pub fn open(body: &str) -> Result<Vec<Page>> {
    let value: Json = serde_json::from_str(body).map_err(|e| Error::Corrupt(e.to_string()))?;
    let mut tree = Tree {
        nodes: Vec::new(),
        cut: false,
    };
    tree.push(None, &value, 0);
    Ok(vec![Page::Tree(tree)])
}

impl Tree {
    fn push(&mut self, key: Option<String>, value: &Json, depth: usize) {
        if self.nodes.len() >= limit::NODES {
            self.cut = true;
            return;
        }
        let at = self.nodes.len();
        let deep = depth >= limit::DEPTH;
        let val = match value {
            Json::Null => Val::Null,
            Json::Bool(b) => Val::Bool(*b),
            Json::Number(n) => Val::Number(n.clone()),
            Json::Str(s) => Val::Str(cut(s, 200).to_string()),
            Json::Object(o) => Val::Object(o.len()),
            Json::Array(a) => Val::Array(a.len()),
        };
        self.nodes.push(Node {
            depth,
            key,
            value: val,
            end: at,
        });
        if !deep {
            match value {
                Json::Object(o) => {
                    for (k, v) in o {
                        self.push(Some(k.clone()), v, depth + 1);
                    }
                }
                Json::Array(a) => {
                    for v in a {
                        self.push(None, v, depth + 1);
                    }
                }
                _ => {}
            }
        }
        self.nodes[at].end = self.nodes.len() - 1;
    }

    /// Whether a node has children to fold.
    pub fn foldable(&self, node: usize) -> bool {
        self.nodes.get(node).is_some_and(|n| n.end > node)
    }

    /// Every container at or below `depth`, to start a view collapsed.
    pub fn folded_from(&self, depth: usize) -> HashSet<usize> {
        (0..self.nodes.len())
            .filter(|&i| self.foldable(i) && self.nodes[i].depth >= depth)
            .collect()
    }

    /// The rows a reader sees, with `folded` containers closed.
    pub fn rows(&self, folded: &HashSet<usize>) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut i = 0;
        while i < self.nodes.len() {
            let node = &self.nodes[i];
            let closed = folded.contains(&i) && self.foldable(i);
            rows.push(Row {
                node: i,
                line: self.line(node, self.foldable(i), closed),
            });
            i = if closed { node.end + 1 } else { i + 1 };
        }
        if self.cut {
            rows.push(Row {
                node: usize::MAX,
                line: Line::styled("… more not shown", DIM),
            });
        }
        rows
    }

    fn line(&self, node: &Node, foldable: bool, closed: bool) -> Line {
        let mut line = Line::default();
        line.push(" ".repeat(node.depth * 2), Style::default());
        line.push(
            match (foldable, closed) {
                (false, _) => "  ",
                (true, true) => "▸ ",
                (true, false) => "▾ ",
            },
            DIM,
        );
        if let Some(key) = &node.key {
            line.push(cut(key, 100), Style::default().fg(Color::Cyan));
            line.push(": ", DIM);
        }
        let (text, color, count) = match &node.value {
            Val::Null => ("null".to_string(), Color::Magenta, None),
            Val::Bool(b) => (b.to_string(), Color::Magenta, None),
            Val::Number(n) => (n.clone(), Color::Yellow, None),
            Val::Str(s) => (format!("\"{s}\""), Color::Green, None),
            Val::Object(n) => (
                if closed { "{…}" } else { "{" }.to_string(),
                Color::Reset,
                Some((*n, "key")),
            ),
            Val::Array(n) => (
                if closed { "[…]" } else { "[" }.to_string(),
                Color::Reset,
                Some((*n, "item")),
            ),
        };
        line.push(text, Style::default().fg(color));
        if let Some((n, unit)) = count {
            line.push(format!(" {n} {unit}{}", if n == 1 { "" } else { "s" }), DIM);
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(src: &str) -> Tree {
        match open(src).unwrap().remove(0) {
            Page::Tree(t) => t,
            _ => panic!(),
        }
    }

    #[test]
    fn folding_hides_children() {
        let t = tree(r#"{"a":{"b":1,"c":[true,null]},"d":"x"}"#);
        let open: Vec<String> = t
            .rows(&HashSet::new())
            .iter()
            .map(|r| r.line.text())
            .collect();
        assert_eq!(open.len(), 7);
        assert_eq!(open[0], "▾ { 2 keys");
        assert_eq!(open[1], "  ▾ a: { 2 keys");
        let folded: HashSet<usize> = [1].into();
        let closed: Vec<String> = t.rows(&folded).iter().map(|r| r.line.text()).collect();
        assert_eq!(closed, ["▾ { 2 keys", "  ▸ a: {…} 2 keys", "    d: \"x\""]);
    }

    #[test]
    fn keeps_document_order_and_escapes_are_cleaned() {
        let t = tree("{\"z\":1,\"a\":\"\\u001b[31mred\"}");
        let rows = t.rows(&HashSet::new());
        assert_eq!(rows[1].line.text(), "    z: 1");
        assert_eq!(rows[2].line.text(), "    a: \"red\"");
    }

    #[test]
    fn deep_nesting_stops_at_the_cap() {
        let src = "[".repeat(100) + &"]".repeat(100);
        let t = tree(&src);
        assert!(t.nodes.len() <= limit::DEPTH + 1);
    }

    #[test]
    fn bad_json_is_an_error() {
        assert!(open("{\"a\":").is_err());
    }
}
