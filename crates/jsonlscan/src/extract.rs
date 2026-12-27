//! Extracting fields from a line in one pass that also validates all of it.
//!
//! A serde `DeserializeSeed` walks the line along the query's paths (a tree): wanted values
//! are taken as sonic-rs `LazyValue`s (borrowed raw slices), everything else goes through
//! `IgnoredAny`, which the parser still validates. A path that runs into another type (a key
//! looked up in a string or array, an index in an object) leaves its value missing. Of
//! duplicate keys in an object, the last counts (as in Python's `json`).

use std::borrow::Cow;
use std::fmt;
use std::sync::LazyLock;

use memchr::memmem::Finder;
use serde::Deserialize as _;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use sonic_rs::{JsonType, JsonValueTrait, LazyValue};

use crate::path::{FieldPath, Segment};
use crate::value::ValRef;

/// A position in the path tree.
#[derive(Debug, Default)]
struct Node {
    /// The slots of the paths that end here.
    slots: Vec<usize>,
    keys: Vec<(String, Node)>,
    indices: Vec<(usize, Node)>,
    /// For a node with slots: the paths that go deeper, as a tree of their own (run on the
    /// value taken here), with the slot of each of its paths.
    nested: Option<(Box<PathTree>, Vec<usize>)>,
    /// Every slot at or below this node (cleared when its key repeats in an object).
    all_slots: Vec<usize>,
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

/// A wanted node takes its value whole: the paths below it run on that value.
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
    if !below.is_empty() {
        let mut slots = Vec::with_capacity(below.len());
        let mut paths = Vec::with_capacity(below.len());
        for (slot, segments) in below {
            slots.push(slot);
            paths.push(FieldPath::new(segments).expect("a descendant's path has segments"));
        }
        node.nested = Some((Box::new(PathTree::new(&paths)), slots));
    }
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

/// Fill in `all_slots` of `node` and every node below it.
fn index_slots(node: &mut Node) -> Vec<usize> {
    let mut all = node.slots.clone();
    if let Some((_, slots)) = &node.nested {
        all.extend(slots);
    }
    for (_, child) in &mut node.keys {
        all.extend(index_slots(child));
    }
    for (_, child) in &mut node.indices {
        all.extend(index_slots(child));
    }
    node.all_slots.clone_from(&all);
    all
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
        index_slots(&mut root);
        Self {
            root,
            len: paths.len(),
        }
    }

    /// The values of the paths in `line`, by slot. `None` when the line isn't valid JSON, which
    /// includes being UTF-8.
    pub(crate) fn extract<'a>(&self, line: &'a [u8]) -> Option<Vec<Option<LazyValue<'a>>>> {
        // The strings of a `LazyValue` rely on this check: `Deserializer::end` doesn't report it.
        // Once per line, with `simdutf8`: `std`'s check is 2.5x slower on text that isn't ASCII.
        let line = simdutf8::basic::from_utf8(line).ok()?;
        // sonic-rs can't visit a number outside the float range (`1e400`, valid JSON). Looking
        // out for them costs a second pass over what is walked into, so only when it failed.
        let out = self
            .extract_str(line, false)
            .or_else(|| self.extract_str(line, true))?;
        // sonic-rs's `skip_escaped_chars` advances 5 bytes on `\u` without checking hex digits.
        valid_unicode_escapes(line.as_bytes()).then_some(out)
    }

    fn extract_str<'a>(
        &self,
        line: &'a str,
        any_number: bool,
    ) -> Option<Vec<Option<LazyValue<'a>>>> {
        let mut out: Vec<Option<LazyValue<'a>>> = (0..self.len).map(|_| None).collect();
        let mut de = sonic_rs::Deserializer::from_str(line).utf8_lossy();
        let seed = NodeSeed {
            node: &self.root,
            out: &mut out,
            line,
            any_number,
        };
        seed.deserialize(&mut de).ok()?;
        de.end().ok()?;
        Some(out)
    }

    /// The values of the paths in `text`, into `out` at `slots`. Returns `false` when `text`
    /// isn't valid JSON.
    fn extract_into<'a>(
        &self,
        text: &'a str,
        any_number: bool,
        slots: &[usize],
        out: &mut [Option<LazyValue<'a>>],
    ) -> bool {
        let Some(values) = self.extract_str(text, any_number) else {
            return false;
        };
        for (i, slot) in slots.iter().enumerate() {
            out[*slot] = values[i].clone();
        }
        true
    }
}

struct NodeSeed<'n, 'o, 'a> {
    node: &'n Node,
    out: &'o mut [Option<LazyValue<'a>>],
    line: &'a str,
    /// Whether a number may be outside the float range (see [`PathTree::extract`]).
    any_number: bool,
}

impl<'n, 'a> NodeSeed<'n, '_, 'a> {
    /// For a node below this one.
    fn child(&mut self, node: &'n Node) -> NodeSeed<'n, '_, 'a> {
        NodeSeed {
            node,
            out: self.out,
            line: self.line,
            any_number: self.any_number,
        }
    }

    /// The text of `value`, as a part of the line (a string with escapes is a copy).
    fn text_of(&self, value: &LazyValue<'a>) -> Option<&'a str> {
        let raw = value.as_raw_str();
        let start = (raw.as_ptr() as usize).checked_sub(self.line.as_ptr() as usize)?;
        self.line.get(start..start.checked_add(raw.len())?)
    }
}

impl<'de: 'a, 'a> DeserializeSeed<'de> for NodeSeed<'_, '_, 'a> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        if self.node.slots.is_empty() {
            if !self.any_number {
                return deserializer.deserialize_any(NodeVisitor(self));
            }
            let value = LazyValue::deserialize(deserializer)?;
            return match self.text_of(&value) {
                Some(text) if matches!(value.get_type(), JsonType::Array | JsonType::Object) => {
                    sonic_rs::Deserializer::from_str(text)
                        .utf8_lossy()
                        .deserialize_any(NodeVisitor(self))
                        .map_err(de::Error::custom)
                }
                // Nothing is below it.
                _ if ValRef::from_lazy(&value).is_some() => Ok(()),
                _ => Err(de::Error::custom("invalid value")),
            };
        }
        let value = LazyValue::deserialize(deserializer)?;
        if let Some((tree, slots)) = &self.node.nested {
            // Deeper paths: the same extraction on the value's text, a part of the line.
            match self.text_of(&value) {
                Some(text) => {
                    if !tree.extract_into(text, self.any_number, slots, self.out) {
                        return Err(de::Error::custom("invalid nested JSON"));
                    }
                }
                None => slots.iter().for_each(|slot| self.out[*slot] = None),
            }
        }
        for slot in &self.node.slots {
            self.out[*slot] = Some(value.clone());
        }
        Ok(())
    }
}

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
struct NodeVisitor<'n, 'o, 'a>(NodeSeed<'n, 'o, 'a>);

impl<'de: 'a, 'a> Visitor<'de> for NodeVisitor<'_, '_, 'a> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        let mut seed = self.0;
        while let Some(Key(key)) = map.next_key::<Key<'de>>()? {
            if let Some(child) = seed.node.key(&key) {
                // A repeated key: the last one counts, without leftovers of the earlier.
                for slot in &child.all_slots {
                    seed.out[*slot] = None;
                }
                map.next_value_seed(seed.child(child))?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<(), S::Error> {
        let mut seed = self.0;
        let mut index = 0;
        loop {
            let more = match seed.node.index(index) {
                Some(child) => seq.next_element_seed(seed.child(child))?.is_some(),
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

/// Check that every `\uXXXX` escape in a line sonic-rs already accepted has four ASCII hex digits.
///
/// Up to the first invalid `\u`, sonic-rs's string and escape state matches RFC 8259, so every
/// `\` is inside a string and a `\u` with an odd number of preceding backslashes is a unicode
/// escape whose next four bytes must be ASCII hex digits.
fn valid_unicode_escapes(bytes: &[u8]) -> bool {
    static FINDER: LazyLock<Finder<'static>> = LazyLock::new(|| Finder::new(b"\\u"));
    for i in FINDER.find_iter(bytes) {
        let mut backslashes = 1;
        while i >= backslashes && bytes[i - backslashes] == b'\\' {
            backslashes += 1;
        }
        if backslashes % 2 == 1 {
            let Some(hex) = bytes.get(i + 2..i + 6) else {
                return false;
            };
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return false;
            }
        }
    }
    true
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
    fn lines_are_utf_8() {
        let paths = ["a", "a.b", "c"].map(|p| FieldPath::parse(p).unwrap());
        let tree = PathTree::new(&paths);
        let valid = |line: &[u8]| tree.extract(line).is_some();
        assert!(valid(
            "{\"a\":{\"b\":\"ü\"},\"c\":\"日\",\"ä\":\"😀\"}".as_bytes()
        ));
        for bytes in [
            &b"\xFC"[..],
            b"\xF0",
            b"\xE6\x97",
            b"\xED\xA0\x80",
            b"\xC0\x80",
        ] {
            let line =
                |before: &str, after: &str| [before.as_bytes(), bytes, after.as_bytes()].concat();
            // In a wanted value, below one, in other values and keys, and outside of strings.
            assert!(!valid(&line("{\"a\":\"x", "\"}")));
            assert!(!valid(&line("{\"c\":\"", "x\"}")));
            assert!(!valid(&line("{\"a\":{\"b\":\"x", "\"}}")));
            assert!(!valid(&line("{\"z\":\"", "\",\"c\":1}")));
            assert!(!valid(&line("{\"c\":1,\"z\":\"", "\"}")));
            assert!(!valid(&line("{\"c\":1,\"", "\":2}")));
            assert!(!valid(&line("{\"c\":1}", "")));
        }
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
    fn numbers_outside_the_float_range_are_valid() {
        for number in ["1e400", "-1e400", &"9".repeat(400)] {
            assert_eq!(run(&["a.b"], number), some(&[None]));
            let line = format!(r#"{{"a":{number},"c":{{"d":[{number},{{"e":1}}]}}}}"#);
            assert_eq!(
                run(&["a.b", "a[0]", "c.d[0].x", "c.d[1].e"], &line),
                some(&[None, None, None, Some("1")])
            );
            assert_eq!(
                run(&["a", "a.b", "c.d", "c.d[0].x", "c.d[1].e"], &line),
                some(&[
                    Some(number),
                    None,
                    Some(&format!(r#"[{number},{{"e":1}}]"#)),
                    None,
                    Some("1")
                ])
            );
            // What the rest of the line holds doesn't matter, but it has to be valid.
            for (rest, valid) in [
                (r#""a\nb \ud83d""#, true),
                (r#"{"\u0064":"a\nb"}"#, true),
                ("null", true),
                (r#""\q""#, false),
                (r#""\u12""#, false),
                (r#"{"d":"\q"}"#, false),
                ("[1", false),
                ("01", false),
                ("1.", false),
                ("1e", false),
                ("nul", false),
            ] {
                let line = format!(r#"{{"a":{number},"c":{rest}}}"#);
                for paths in [&["a.b", "c.d"][..], &["a.b", "c", "c.d"], &["a.b"]] {
                    let out = run(paths, &line);
                    assert_eq!(out.is_some(), valid, "{paths:?} {line}");
                    if rest.starts_with('{') && valid && paths.len() > 1 {
                        assert_eq!(out.unwrap().pop().unwrap().unwrap(), r#""a\nb""#);
                    }
                }
            }
        }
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
        assert_eq!(
            run(&["m", "m.u.in"], r#"{"m":"text"}"#),
            some(&[Some(r#""text""#), None])
        );
    }

    #[test]
    fn escaped_and_duplicate_keys() {
        assert_eq!(run(&["ty"], r#"{"ty":1}"#), some(&[Some("1")]));
        // The last of duplicate keys wins, without leftovers, also inside a value taken whole.
        assert_eq!(run(&["a"], r#"{"a":1,"a":2}"#), some(&[Some("2")]));
        assert_eq!(run(&["a.b"], r#"{"a":{"b":1},"a":null}"#), some(&[None]));
        assert_eq!(run(&["a.b"], r#"{"a":{"b":1},"a":{"c":2}}"#), some(&[None]));
        assert_eq!(run(&["a.b"], r#"{"a":{"b":1,"b":2}}"#), some(&[Some("2")]));
        assert_eq!(
            run(&["a", "a.b"], r#"{"a":{"b":1,"b":2}}"#),
            some(&[Some(r#"{"b":1,"b":2}"#), Some("2")])
        );
    }

    #[test]
    fn invalid_unicode_escapes_in_ignored_or_raw_fields_are_rejected() {
        for invalid in [
            r#"{"a":1,"b":"\uZZZZ"}"#,
            r#"{"a":1,"b":"\u12\""}"#,
            r#"{"a":1,"b":"\u123""}"#,
            r#"{"a":1,"b":"\u123"}"#,
            r#"{"a":1,"b":"\\\uZZZZ"}"#,
            r#"{"a":1,"b":"\u12\u3456"}"#,
            r#"{"a":1,"b":{"k":"\uZZZZ"}}"#,
            r#"{"a":1,"b":{"\uZZZZ":2}}"#,
            r#"{"a":1,"b":["\uZZZZ"]}"#,
            r#"{"a":{"x":"\uZZZZ"}}"#,
            r#"{"a":1e400,"b":"\uZZZZ"}"#,
        ] {
            assert_eq!(run(&["a"], invalid), None, "{invalid}");
        }
        for valid in [
            r#"{"a":1,"b":"\\uZZZZ"}"#,
            r#"{"a":1,"b":"\\\\uZZZZ"}"#,
            r#"{"a":1,"b":"\u005cuZZZZ"}"#,
            r#"{"a":1,"b":"\u0041\u006f\u00AF"}"#,
            r#"{"a":1e400,"b":"\\uZZZZ"}"#,
        ] {
            assert!(run(&["a"], valid).is_some(), "{valid}");
        }
    }
}
