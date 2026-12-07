//! Extracting fields from a line in one pass that also validates all of it.
//!
//! A serde `DeserializeSeed` walks the line along the query's paths (a tree): wanted values
//! are taken as sonic-rs `LazyValue`s (borrowed raw slices), everything else goes through
//! `IgnoredAny`, which the parser still validates. A path that runs into another type (a key
//! looked up in a string or array, an index in an object) leaves its value missing.

use std::borrow::Cow;
use std::fmt;

use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use sonic_rs::{LazyValue, PointerNode};

use crate::path::{FieldPath, Segment};

/// A position in the path tree.
#[derive(Debug, Default)]
struct Node {
    /// The slots of the paths that end here.
    slots: Vec<usize>,
    keys: Vec<(String, Node)>,
    indices: Vec<(usize, Node)>,
    /// For a node with slots: the slots of the paths that go deeper, with the rest of their
    /// path (looked up in the value taken here).
    nested: Vec<(usize, Vec<PointerNode>)>,
}

impl Node {
    fn child(&mut self, segment: &Segment) -> &mut Self {
        match segment {
            Segment::Key(key) => {
                let pos = self
                    .keys
                    .iter()
                    .position(|(k, _)| k == key)
                    .unwrap_or_else(|| {
                        self.keys.push((key.clone(), Self::default()));
                        self.keys.len() - 1
                    });
                &mut self.keys[pos].1
            }
            Segment::Index(index) => {
                let pos = self
                    .indices
                    .iter()
                    .position(|(i, _)| i == index)
                    .unwrap_or_else(|| {
                        self.indices.push((*index, Self::default()));
                        self.indices.len() - 1
                    });
                &mut self.indices[pos].1
            }
        }
    }

    fn key(&self, key: &str) -> Option<&Self> {
        self.keys.iter().find_map(|(k, n)| (k == key).then_some(n))
    }

    fn index(&self, index: usize) -> Option<&Self> {
        self.indices
            .iter()
            .find_map(|(i, n)| (*i == index).then_some(n))
    }
}

/// A wanted node takes its value whole: the paths below it become lookups in that value.
fn collapse(node: &mut Node) {
    if node.slots.is_empty() {
        for (_, child) in &mut node.keys {
            collapse(child);
        }
        for (_, child) in &mut node.indices {
            collapse(child);
        }
        return;
    }
    let mut below = Vec::new();
    descendants(node, &mut Vec::new(), &mut below);
    node.nested = below
        .into_iter()
        .map(|(slot, path)| (slot, pointer(&path)))
        .collect();
    node.keys.clear();
    node.indices.clear();
}

/// The slots below `node`, with their path from it.
fn descendants(node: &Node, prefix: &mut Vec<Segment>, out: &mut Vec<(usize, Vec<Segment>)>) {
    let children = node
        .keys
        .iter()
        .map(|(k, n)| (Segment::Key(k.clone()), n))
        .chain(node.indices.iter().map(|(i, n)| (Segment::Index(*i), n)));
    for (segment, child) in children {
        prefix.push(segment);
        out.extend(child.slots.iter().map(|slot| (*slot, prefix.clone())));
        descendants(child, prefix, out);
        prefix.pop();
    }
}

fn pointer(segments: &[Segment]) -> Vec<PointerNode> {
    segments
        .iter()
        .map(|s| match s {
            Segment::Key(k) => PointerNode::Key(k.clone().into()),
            Segment::Index(i) => PointerNode::Index(*i),
        })
        .collect()
}

/// The paths of a query, as a tree.
#[derive(Debug, Default)]
pub(crate) struct PathTree {
    root: Node,
    len: usize,
}

impl PathTree {
    /// A tree of `paths`; slot `i` is `paths[i]`.
    pub(crate) fn new(paths: &[FieldPath]) -> Self {
        let mut root = Node::default();
        for (slot, path) in paths.iter().enumerate() {
            let mut node = &mut root;
            for segment in path.segments() {
                node = node.child(segment);
            }
            node.slots.push(slot);
        }
        collapse(&mut root);
        Self {
            root,
            len: paths.len(),
        }
    }

    /// The values of the paths in `line`, by slot. `None` when the line isn't valid JSON.
    pub(crate) fn extract<'a>(&self, line: &'a [u8]) -> Option<Vec<Option<LazyValue<'a>>>> {
        let mut out: Vec<Option<LazyValue<'a>>> = (0..self.len).map(|_| None).collect();
        let mut de = sonic_rs::Deserializer::from_slice(line);
        NodeSeed {
            node: &self.root,
            out: &mut out,
            line,
        }
        .deserialize(&mut de)
        .ok()?;
        de.end().ok()?;
        Some(out)
    }
}

struct NodeSeed<'n, 'o, 'a> {
    node: &'n Node,
    out: &'o mut [Option<LazyValue<'a>>],
    line: &'a [u8],
}

impl<'de: 'a, 'a> DeserializeSeed<'de> for NodeSeed<'_, '_, 'a> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        if self.node.slots.is_empty() {
            return deserializer.deserialize_any(NodeVisitor {
                node: self.node,
                out: self.out,
                line: self.line,
            });
        }
        let value = LazyValue::deserialize(deserializer)?;
        if !self.node.nested.is_empty() {
            // Deeper paths: look them up in the value's text, which is part of the line.
            let raw = value.as_raw_str().as_bytes();
            let start = (raw.as_ptr() as usize).wrapping_sub(self.line.as_ptr() as usize);
            if let Some(text) = self.line.get(start..start + raw.len()) {
                for (slot, path) in &self.node.nested {
                    self.out[*slot] = sonic_rs::get(text, path.iter()).ok();
                }
            }
        }
        for slot in &self.node.slots {
            self.out[*slot] = Some(value.clone());
        }
        Ok(())
    }
}

use serde::Deserialize as _;

/// An object key, borrowed when it has no escapes.
struct Key<'de>(Cow<'de, str>);

impl<'de> serde::Deserialize<'de> for Key<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = Key<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object key")
            }
            fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Key<'de>, E> {
                Ok(Key(Cow::Borrowed(v)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Key<'de>, E> {
                Ok(Key(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Key<'de>, E> {
                Ok(Key(Cow::Owned(v)))
            }
        }
        deserializer.deserialize_str(KeyVisitor)
    }
}

/// Walks a value that isn't wanted itself, into the children that are.
struct NodeVisitor<'n, 'o, 'a> {
    node: &'n Node,
    out: &'o mut [Option<LazyValue<'a>>],
    line: &'a [u8],
}

impl<'de: 'a, 'a> Visitor<'de> for NodeVisitor<'_, '_, 'a> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        while let Some(Key(key)) = map.next_key::<Key<'de>>()? {
            match self.node.key(&key) {
                Some(child) => map.next_value_seed(NodeSeed {
                    node: child,
                    out: &mut *self.out,
                    line: self.line,
                })?,
                None => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<(), S::Error> {
        let mut index = 0;
        loop {
            let more = match self.node.index(index) {
                Some(child) => seq
                    .next_element_seed(NodeSeed {
                        node: child,
                        out: &mut *self.out,
                        line: self.line,
                    })?
                    .is_some(),
                None => seq.next_element::<IgnoredAny>()?.is_some(),
            };
            if !more {
                return Ok(());
            }
            index += 1;
        }
    }

    // Any other value: the wanted children aren't there (missing).
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_i128<E: de::Error>(self, _: i128) -> Result<(), E> {
        Ok(())
    }
    fn visit_u128<E: de::Error>(self, _: u128) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_borrowed_str<E: de::Error>(self, _: &'de str) -> Result<(), E> {
        Ok(())
    }
    fn visit_string<E: de::Error>(self, _: String) -> Result<(), E> {
        Ok(())
    }
    fn visit_bytes<E: de::Error>(self, _: &[u8]) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(paths: &[&str], line: &str) -> Option<Vec<Option<String>>> {
        let paths: Vec<FieldPath> = paths.iter().map(|p| FieldPath::parse(p).unwrap()).collect();
        let tree = PathTree::new(&paths);
        tree.extract(line.as_bytes()).map(|values| {
            values
                .into_iter()
                .map(|v| v.map(|v| v.as_raw_str().to_owned()))
                .collect()
        })
    }

    fn some(values: &[Option<&str>]) -> Option<Vec<Option<String>>> {
        Some(values.iter().map(|v| v.map(str::to_owned)).collect())
    }

    #[test]
    fn takes_wanted_values_and_validates_the_rest() {
        let line =
            r#"{"type":"user","m":{"u":{"in":3},"c":[{"t":"a"},{"t":"b"}]},"z":[1,{"q":null}]}"#;
        assert_eq!(
            run(&["type", "m.u.in", "m.c[1].t", "nope", "m.c[5]"], line),
            some(&[Some(r#""user""#), Some("3"), Some(r#""b""#), None, None])
        );
        // Broken inside a wanted value, after the wanted fields, or with trailing text: invalid.
        assert_eq!(run(&["m"], r#"{"m":{"x": broken}}"#), None);
        assert_eq!(run(&["m"], r#"{"m":"a\qb"}"#), None);
        assert_eq!(run(&["type"], r#"{"type":"user","a":1, BROKEN"#), None);
        assert_eq!(run(&["type"], r#"{"type":"user"} x"#), None);
        assert_eq!(run(&["type"], r#"{"type":"user","z":[1,2"#), None);
    }

    #[test]
    fn wrong_types_along_a_path_are_missing() {
        for line in [
            r#"{"a":"s"}"#,
            r#"{"a":[1]}"#,
            r#"{"a":null}"#,
            "[1,2]",
            "42",
            r#""s""#,
        ] {
            assert_eq!(run(&["a.b"], line), some(&[None]), "{line}");
        }
        // Keys and indices at one position: whichever the line has.
        assert_eq!(
            run(&["a.b", "a[0]"], r#"{"a":{"b":1}}"#),
            some(&[Some("1"), None])
        );
        assert_eq!(
            run(&["a.b", "a[0]"], r#"{"a":[7]}"#),
            some(&[None, Some("7")])
        );
    }

    #[test]
    fn a_wanted_value_and_paths_below_it() {
        let line = r#"{"m":{"u":{"in":3,"out":4}},"k":1}"#;
        assert_eq!(
            run(&["m.u.in", "m", "m.u.out", "k"], line),
            some(&[
                Some("3"),
                Some(r#"{"u":{"in":3,"out":4}}"#),
                Some("4"),
                Some("1")
            ])
        );
        assert_eq!(
            run(&["m", "m.u.in"], line),
            some(&[Some(r#"{"u":{"in":3,"out":4}}"#), Some("3")])
        );
    }

    #[test]
    fn escaped_keys_and_duplicate_keys() {
        assert_eq!(run(&["ty"], r#"{"ty":1}"#), some(&[Some("1")]));
        // The last of duplicate keys wins (as in Python's json).
        assert_eq!(run(&["a"], r#"{"a":1,"a":2}"#), some(&[Some("2")]));
    }
}
