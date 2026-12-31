use relate_model::folder_codec::CodecErrorKind;
use relate_model::CypherValue;

use super::{edit, entry, items, set, str};
use crate::{inline, parse, Context, Edits, Syntax};

#[test]
fn a_byte_order_mark_is_rendered_as_an_escape_in_both_syntaxes() {
    assert_eq!(
        inline(&str("a\u{feff}b"), Context::Flow, Syntax::Json).unwrap(),
        r#""a\ufeffb""#
    );
    // The plain YAML form must not hold the mark raw either: the reader
    // refuses a byte order mark inside a document.
    assert_eq!(
        inline(&str("a\u{feff}b"), Context::Flow, Syntax::Yaml).unwrap(),
        r#""a\ufeffb""#
    );
}

#[test]
fn json_renders_strings_double_quoted() {
    assert_eq!(
        inline(&str("plain"), Context::Flow, Syntax::Json).unwrap(),
        "\"plain\""
    );
    assert_eq!(
        inline(&str("plain"), Context::Flow, Syntax::Yaml).unwrap(),
        "plain"
    );
    assert_eq!(
        inline(&str("a\"b\\\n\u{1}"), Context::Flow, Syntax::Json).unwrap(),
        r#""a\"b\\\n\u0001""#
    );
    assert_eq!(
        inline(&CypherValue::Float(1.5), Context::Flow, Syntax::Json).unwrap(),
        "1.5"
    );
    assert_eq!(
        inline(&CypherValue::Int(-3), Context::Flow, Syntax::Json).unwrap(),
        "-3"
    );
    let out = edit(r#"{"a": 1, "b": "x"}"#, Syntax::Json, |e, root| {
        set(e, root, "a", &str("one")).unwrap();
        set(e, root, "b", &str("y")).unwrap();
    });
    assert_eq!(out, r#"{"a": "one", "b": "y"}"#);
}

#[test]
fn json_refuses_non_finite_floats() {
    for f in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let error = inline(&CypherValue::Float(f), Context::Flow, Syntax::Json).unwrap_err();
        assert_eq!(error.kind, CodecErrorKind::Unsupported, "{error}");
    }
    assert_eq!(
        inline(&CypherValue::Float(f64::NAN), Context::Block, Syntax::Yaml).unwrap(),
        ".nan"
    );
    let text = r#"{"a": 1}"#;
    let root = parse("f", text).unwrap();
    let mut edits = Edits::new("f", text, Syntax::Json);
    assert!(set(&mut edits, &root, "a", &CypherValue::Float(f64::NAN)).is_err());
}

#[test]
fn json_object_entries_insert_and_remove_comma_aware() {
    let one_line = r#"{"a": 1, "b": 2, "c": 3}"#;
    let insert = |text: &str| {
        edit(text, Syntax::Json, |e, root| {
            let entry = entry(root, "new key", &CypherValue::Int(9), Syntax::Json);
            e.append(root, "obj", &[entry]).unwrap();
        })
    };
    assert_eq!(
        insert(one_line),
        r#"{"a": 1, "b": 2, "c": 3, "new key": 9}"#
    );
    assert_eq!(insert("{}"), r#"{"new key": 9}"#);
    assert_eq!(
        insert("{\n  \"a\": 1,\n  \"b\": [1]\n}\n"),
        "{\n  \"a\": 1,\n  \"b\": [1],\n  \"new key\": 9\n}\n"
    );
    let remove = |text: &str, keys: &[&str]| {
        edit(text, Syntax::Json, |e, root| {
            keys.iter().for_each(|k| e.remove(root, "obj", k).unwrap());
        })
    };
    assert_eq!(remove(one_line, &["a"]), r#"{"b": 2, "c": 3}"#);
    assert_eq!(remove(one_line, &["b"]), r#"{"a": 1, "c": 3}"#);
    assert_eq!(remove(one_line, &["c"]), r#"{"a": 1, "b": 2}"#);
    assert_eq!(remove(one_line, &["b", "c"]), r#"{"a": 1}"#);
    assert_eq!(remove(one_line, &["a", "b"]), r#"{"c": 3}"#);
    assert_eq!(remove(one_line, &["a", "c"]), r#"{"b": 2}"#);
    assert_eq!(remove(one_line, &["a", "b", "c"]), "{}");
    assert_eq!(
        remove("{\n  \"a\": 1,\n  \"b\": {\"x\": 2}\n}\n", &["b"]),
        "{\n  \"a\": 1\n}\n"
    );
    assert_eq!(
        remove("{\n  \"a\": 1,\n  \"b\": 2\n}\n", &["a", "b"]),
        "{}\n"
    );
    let replaced = edit(one_line, Syntax::Json, |e, root| {
        for k in ["a", "b", "c"] {
            e.remove(root, "obj", k).unwrap();
        }
        let entry = entry(root, "z", &str("v"), Syntax::Json);
        e.append(root, "obj", &[entry]).unwrap();
    });
    assert_eq!(replaced, r#"{"z": "v"}"#);
    let mixed = edit(one_line, Syntax::Json, |e, root| {
        e.remove(root, "obj", "c").unwrap();
        set(e, root, "a", &str("x")).unwrap();
        let entry = entry(root, "d", &CypherValue::Bool(true), Syntax::Json);
        e.append(root, "obj", &[entry]).unwrap();
    });
    assert_eq!(mixed, r#"{"a": "x", "b": 2, "d": true}"#);
}

#[test]
fn json_array_items_append_and_remove_comma_aware() {
    let text = "{\"xs\": [\n    1,\n    2,\n    3\n  ],\n  \"ys\": []\n}";
    let out = edit(text, Syntax::Json, |e, root| {
        let xs = root.get("xs").unwrap();
        e.remove_item(xs, "xs", 0).unwrap();
        e.remove_item(xs, "xs", 2).unwrap();
        e.push_item(xs, "xs", "4").unwrap();
        e.push_item(root.get("ys").unwrap(), "ys", "\"a\"").unwrap();
        e.push_item(root.get("ys").unwrap(), "ys", "\"b\"").unwrap();
    });
    assert_eq!(
        out,
        "{\"xs\": [\n    2,\n    4\n  ],\n  \"ys\": [\"a\", \"b\"]\n}"
    );
    let out = edit("[1, 2, 3]", Syntax::Json, |e, root| {
        (0..3).for_each(|i| e.remove_item(root, "xs", i).unwrap());
    });
    assert_eq!(out, "[]");
}

#[test]
fn flow_yaml_collections_edit_comma_aware() {
    let text = "on: [push, pull_request] # events\nenv: {A: 1, B: two}\n";
    let out = edit(text, Syntax::Yaml, |e, root| {
        let on = root.get("on").unwrap();
        e.remove_item(on, "on", 0).unwrap();
        e.push_item(on, "on", "release").unwrap();
        let env = root.get("env").unwrap();
        e.remove(env, "env", "A").unwrap();
        let entry = entry(env, "C", &str("a, b"), Syntax::Yaml);
        e.append(env, "env", &[entry]).unwrap();
    });
    assert_eq!(
        out,
        "on: [pull_request, release] # events\nenv: {B: two, C: \"a, b\"}\n"
    );
    assert_eq!(items(parse("f", &out).unwrap().get("on").unwrap()).len(), 2);
}

#[test]
fn a_scalar_set_inside_a_flow_collection_quotes_flow_indicators() {
    let value = str("a, b");
    let out = edit("m: {k: x}\nl: [x]\nb: x\n", Syntax::Yaml, |e, root| {
        set(e, root.get("m").unwrap(), "k", &value).unwrap();
        let item = root.get("l").unwrap().item(0).unwrap();
        e.set_scalar(item, "l[0]", &value).unwrap();
        set(e, root, "b", &value).unwrap();
    });
    assert_eq!(out, "m: {k: \"a, b\"}\nl: [\"a, b\"]\nb: a, b\n");
}
