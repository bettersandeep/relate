use super::*;
use crate::packstream::{decode, encode, FRAMING_LEVELS, MAX_DEPTH};

/// The value levels that fit under the message framing: the engine's cap.
const VALUE_LEVELS: usize = MAX_DEPTH - FRAMING_LEVELS;
use relate::Value;
use relate_test_support::values::wrapped_in_lists;

/// ADR-0328: a byte array result is PackStream Bytes, with the shortest
/// length marker, at any depth.
#[test]
fn bytes_results_are_packstream_bytes() {
    let small = Value::Bytes(vec![0x00, 0x01, 0xFF].into());
    let pack = Pack::from_mdb(&small, ValueCodec::plain_44()).unwrap();
    assert_eq!(pack, Pack::Bytes(vec![0x00, 0x01, 0xFF]));
    assert_eq!(encode(&pack).unwrap(), vec![0xCC, 0x03, 0x00, 0x01, 0xFF]);
    let medium = Value::Bytes(vec![7; 256].into());
    assert_eq!(
        encode(&Pack::from_mdb(&medium, ValueCodec::plain_44()).unwrap()).unwrap()[..3],
        [0xCD, 0x01, 0x00]
    );
    let large = Value::Bytes(vec![7; 65_536].into());
    assert_eq!(
        encode(&Pack::from_mdb(&large, ValueCodec::plain_44()).unwrap()).unwrap()[..5],
        [0xCE, 0x00, 0x01, 0x00, 0x00]
    );
    let nested = Value::List(vec![small].into());
    assert_eq!(
        Pack::from_mdb(&nested, ValueCodec::plain_44()).unwrap(),
        Pack::List(vec![Pack::Bytes(vec![0x00, 0x01, 0xFF])])
    );
}

#[test]
fn encode_depth_limit_matches_decode() {
    fn nested_pack(depth: usize) -> Pack {
        let mut p = Pack::Null;
        for _ in 0..depth {
            p = Pack::List(vec![p]);
        }
        p
    }

    // The engine's value depth (500) fits under the message framing on both
    // the value-conversion and the wire-encoding paths.
    let at_limit = nested_value(VALUE_LEVELS);
    let pack =
        Pack::from_mdb(&at_limit, ValueCodec::plain_44()).expect("500 nested containers convert");
    assert_eq!(pack, nested_pack(VALUE_LEVELS));
    let bytes = encode(&pack).expect("500 nested containers encode");
    assert_eq!(decode(&bytes).unwrap(), pack);

    // The 501st nested container is rejected before any stack overflow.
    let over_limit = nested_value(VALUE_LEVELS + 1);
    assert_eq!(
        Pack::from_mdb(&over_limit, ValueCodec::plain_44()),
        Err(MdbPackError::DepthExceeded)
    );
    assert_eq!(
        encode(&nested_pack(MAX_DEPTH + 1)),
        Err("packstream nesting limit exceeded".into())
    );
}

/// The engine accepts values up to `MAX_VALUE_DEPTH` (500) container levels
/// (ADR-0462) and Bolt carries every one of them: the message framing sits
/// outside the value's levels, so a value at the cap converts and one level
/// more is a typed `MdbPackError::DepthExceeded` refusal, not an abort.
#[test]
fn engine_depth_cap_value_crosses_bolt_and_one_more_is_refused() {
    let value = wrapped_in_lists(relate::Value::Null, relate::MAX_VALUE_DEPTH as usize);
    assert!(value.depth_within(relate::MAX_VALUE_DEPTH));
    assert!(Pack::from_mdb(&value, ValueCodec::plain_44()).is_ok());
    let over = relate::Value::List(vec![value].into());
    assert_eq!(
        Pack::from_mdb(&over, ValueCodec::plain_44()),
        Err(MdbPackError::DepthExceeded)
    );
}

/// `Null` wrapped in `depth` nested lists — the depth-limit test's base
/// over [`wrapped_in_lists`].
fn nested_value(depth: usize) -> relate::Value {
    wrapped_in_lists(relate::Value::Null, depth)
}

fn test_node(id: i64) -> relate::Node {
    relate::Node::new(
        id,
        vec![format!("L{id}")].into(),
        relate_core::PropertyMap::share(std::collections::BTreeMap::new()),
    )
}

fn test_rel(id: i64, start: i64, end: i64) -> relate::Relationship {
    relate::Relationship::new(
        id,
        start,
        end,
        format!("T{id}"),
        relate_core::PropertyMap::share(std::collections::BTreeMap::new()),
    )
}

fn test_path(nodes: Vec<relate::Node>, rels: Vec<relate::Relationship>) -> relate::Value {
    relate::Value::Path(relate::Path { nodes, rels }.into())
}

/// The (nodes, relationships, sequence) lists of the encoded `0x50` Path.
fn path_fields(path: &relate::Value) -> (Vec<Pack>, Vec<Pack>, Vec<Pack>) {
    let Pack::Struct { tag, fields } = Pack::from_mdb(path, ValueCodec::plain_44()).unwrap() else {
        panic!("path must encode as a struct");
    };
    assert_eq!(tag, 0x50, "Bolt Path tag");
    assert_eq!(fields.len(), 3, "Path has nodes, relationships, sequence");
    let Pack::List(nodes) = fields[0].clone() else {
        panic!("nodes field must be a list");
    };
    let Pack::List(rels) = fields[1].clone() else {
        panic!("relationships field must be a list");
    };
    let Pack::List(seq) = fields[2].clone() else {
        panic!("sequence field must be a list");
    };
    (nodes, rels, seq)
}

#[test]
fn path_single_forward_hop_is_struct_0x50_with_unbound_rel_0x72() {
    let path = test_path(vec![test_node(1), test_node(2)], vec![test_rel(10, 1, 2)]);
    let (nodes, rels, seq) = path_fields(&path);
    assert_eq!(nodes.len(), 2);
    assert!(
        matches!(nodes[0], Pack::Struct { tag: 0x4E, .. }),
        "nodes reuse the 0x4E Node struct"
    );
    // UnboundRelationship drops start/end: [id, rel_type, properties].
    assert_eq!(rels.len(), 1);
    assert_eq!(
        rels[0],
        Pack::Struct {
            tag: 0x72,
            fields: vec![Pack::Int(10), Pack::String("T10".into()), Pack::Map(vec![])],
        }
    );
    assert_eq!(seq, vec![Pack::Int(1), Pack::Int(1)]);

    // The wire form opens with a 3-field struct and the 0x50 tag.
    let pack = Pack::from_mdb(&path, ValueCodec::plain_44()).unwrap();
    let bytes = encode(&pack).unwrap();
    assert_eq!(&bytes[..2], &[0xB3, 0x50]);
    assert_eq!(decode(&bytes).unwrap(), pack);
}

#[test]
fn path_reverse_hop_negates_relationship_index() {
    // Traversal node 1 -> node 2, but the relationship runs 2 -> 1.
    let path = test_path(vec![test_node(1), test_node(2)], vec![test_rel(10, 2, 1)]);
    let (_, _, seq) = path_fields(&path);
    assert_eq!(seq, vec![Pack::Int(-1), Pack::Int(1)]);
}

#[test]
fn path_multi_hop_mixed_direction_sequence() {
    // nodes 1 -> 2 -> 3; hop 0 uses rel 1->2 (forward), hop 1 uses rel
    // 3->2, so it is traversed against its direction.
    let path = test_path(
        vec![test_node(1), test_node(2), test_node(3)],
        vec![test_rel(10, 1, 2), test_rel(11, 3, 2)],
    );
    let (_, rels, seq) = path_fields(&path);
    assert_eq!(rels.len(), 2);
    assert_eq!(
        seq,
        vec![Pack::Int(1), Pack::Int(1), Pack::Int(-2), Pack::Int(2)]
    );
}

#[test]
fn path_broken_invariant_errors_instead_of_silently_encoding() {
    // The relationship connects neither nodes[0] nor nodes[1]: no sign is
    // correct, so encoding must fail loudly and name the invariant.
    let path = test_path(vec![test_node(1), test_node(2)], vec![test_rel(10, 3, 4)]);
    let err = Pack::from_mdb(&path, ValueCodec::plain_44()).unwrap_err();
    assert!(matches!(err, MdbPackError::PathInvariant(_)), "{err}");
    let err = err.to_string();
    assert!(err.contains("path invariant broken"), "{err}");
    assert!(err.contains("rel 10"), "{err}");
    assert!(err.contains("nodes 1 and 2"), "{err}");

    // A half-connected relationship (start matches, end does not) is just
    // as broken; the old code silently emitted a forward hop here.
    let path = test_path(vec![test_node(1), test_node(2)], vec![test_rel(10, 1, 9)]);
    let err = Pack::from_mdb(&path, ValueCodec::plain_44()).unwrap_err();
    assert!(matches!(err, MdbPackError::PathInvariant(_)), "{err}");
    assert!(err.to_string().contains("path invariant broken"), "{err}");

    // Fewer nodes than rels + 1 cannot form the hops at all.
    let path = test_path(vec![test_node(1)], vec![test_rel(10, 1, 2)]);
    let err = Pack::from_mdb(&path, ValueCodec::plain_44()).unwrap_err();
    assert!(matches!(err, MdbPackError::PathInvariant(_)), "{err}");
    let err = err.to_string();
    assert!(err.contains("path invariant broken"), "{err}");
    assert!(err.contains("1 nodes for 1 relationships"), "{err}");
}

#[test]
fn path_zero_length_has_empty_sequence() {
    let path = test_path(vec![test_node(7)], vec![]);
    let (nodes, rels, seq) = path_fields(&path);
    assert_eq!(nodes.len(), 1);
    assert!(rels.is_empty());
    assert!(seq.is_empty());
}

#[test]
fn path_nested_in_list_in_map_encodes_identically_and_decodes() {
    let path = test_path(vec![test_node(1), test_node(2)], vec![test_rel(10, 1, 2)]);
    let mut map = std::collections::BTreeMap::new();
    map.insert(
        "p".to_string(),
        relate::Value::List(vec![path.clone()].into()),
    );
    let value = relate::Value::map(map);
    let pack = Pack::from_mdb(&value, ValueCodec::plain_44()).unwrap();
    let Pack::Map(entries) = &pack else {
        panic!("root must be a map");
    };
    let Pack::List(list) = &entries[0].1 else {
        panic!("map value must be a list");
    };
    let Pack::Struct { tag, .. } = &list[0] else {
        panic!("nested path must still be a struct");
    };
    assert_eq!(*tag, 0x50);
    assert_eq!(decode(&encode(&pack).unwrap()).unwrap(), pack);

    let (_, rels, seq) = path_fields(&path);
    assert_eq!(rels.len(), 1);
    assert_eq!(seq, vec![Pack::Int(1), Pack::Int(1)]);
}

#[test]
fn path_nesting_respects_the_shared_depth_limit() {
    // A Path is itself a container and its three field lists are real
    // containers on the wire too, so a Path needs two free levels below
    // it: 498 enclosing lists put it exactly at the accepted depth (500
    // containers below the framing); the 499th enclosing list is
    // rejected with the shared nesting-limit error.
    let value = wrapped_in_lists(test_path(vec![], vec![]), VALUE_LEVELS - 2);
    assert!(Pack::from_mdb(&value, ValueCodec::plain_44()).is_ok());
    let over = relate::Value::List(vec![value].into());
    assert_eq!(
        Pack::from_mdb(&over, ValueCodec::plain_44()),
        Err(MdbPackError::DepthExceeded)
    );
}

/// ADR-0484 decision 6: a 5.x graph structure names its element through
/// the engine helpers, which return nothing for the `system` namespace —
/// so a 5.4 encode of its elements fails with the engine `elementId()`
/// precedent's typed error, never a fabricated id, while the 4.4 forms
/// (which carry no element ids at all) encode the same value fine.
#[test]
fn values_54_elements_without_element_ids_fail_typed() {
    let node = relate::Value::Node(test_node(0).into());
    let err = Pack::from_mdb(&node, ValueCodec::at_5_4(relate::Namespace::System)).unwrap_err();
    assert_eq!(err, MdbPackError::ElementIdUnavailable);
    assert_eq!(
        err.to_string(),
        "elements of this namespace have no element ids"
    );
    let rel = relate::Value::Relationship(test_rel(10, 0, 1).into());
    assert_eq!(
        Pack::from_mdb(&rel, ValueCodec::at_5_4(relate::Namespace::System)).unwrap_err(),
        MdbPackError::ElementIdUnavailable
    );
    // The 4.4 structures never name elements, so the namespace axis is
    // unread and the same values encode.
    assert!(Pack::from_mdb(&node, ValueCodec::plain_44()).is_ok());
    assert!(Pack::from_mdb(&rel, ValueCodec::plain_44()).is_ok());
}

/// Decodes, encodes and drops a value at the wire's depth cap, then refuses one
/// level past it: the codec's whole recursion at its deepest, on whatever
/// stack the caller runs it on.
fn round_trip_at_the_cap() {
    let mut value = vec![0x91; VALUE_LEVELS];
    value.push(0xC0);
    let pack = decode(&value).expect("a value at the cap decodes");
    let bytes = encode(&pack).expect("and encodes again");
    assert_eq!(bytes, value);
    drop(pack);
    let mut over = vec![0x91; MAX_DEPTH + 1];
    over.push(0xC0);
    assert!(decode(&over).is_err());
}

/// The stack the cap test runs on, derived from the production connection
/// thread's (`CONNECTION_STACK_BYTES`): a fixed fraction, so a larger
/// production stack never leaves the test proving less than the product
/// holds, and a frame-cost regression of the codec reads red here long
/// before it can overflow the real thread. The fraction leaves the codec
/// `CONNECTION_STACK_BYTES / CAP_TEST_STACK_DIVISOR / MAX_DEPTH` bytes a level.
const CAP_TEST_STACK_DIVISOR: usize = 32;

#[test]
fn the_codec_runs_the_cap_on_a_small_stack() {
    relate_test_support::run_with_stack(
        crate::server::CONNECTION_STACK_BYTES / CAP_TEST_STACK_DIVISOR,
        round_trip_at_the_cap,
    );
}

/// Measurement probe, not a gate: `RELATE_STACK_PROBE_KIB=<n>` runs the cap
/// round trip on an n KiB stack. Re-run the test binary with shrinking sizes
/// (`for k in 128 192 256 320 512; do RELATE_STACK_PROBE_KIB=$k <test binary>
/// --ignored stack_cost_probe; done`) and the smallest size that exits 0 is
/// the per-level frame cost of that platform's debug build times `MAX_DEPTH`.
#[test]
fn direct_encode_record_matches_pack_ast_bytes() {
    let mut props = std::collections::BTreeMap::new();
    props.insert("name".to_string(), Value::String("alice".into()));
    props.insert("age".to_string(), Value::Int(42));
    props.insert("score".to_string(), Value::Float(9.5));
    props.insert("active".to_string(), Value::Bool(true));
    props.insert("none".to_string(), Value::Null);
    let node = relate::Node::new(
        7,
        vec!["Person".to_string(), "Admin".to_string()].into(),
        relate_core::PropertyMap::share(props.clone()),
    );
    let rel = relate::Relationship::new(
        11,
        7,
        8,
        "KNOWS".to_string(),
        relate_core::PropertyMap::share(props.clone()),
    );
    let path = test_path(vec![test_node(1), test_node(2)], vec![test_rel(10, 1, 2)]);
    let row = vec![
        Value::Null,
        Value::Bool(false),
        Value::Bool(true),
        Value::Int(-17),
        Value::Int(123456),
        Value::Float(3.25),
        Value::String("hello".into()),
        Value::Bytes(vec![1, 2, 3].into()),
        Value::Uuid(0x0123_4567_89AB_CDEF_0123_4567_89AB_CDEF),
        Value::List(vec![Value::Int(1), Value::String("x".into())].into()),
        Value::map(props),
        Value::Node(node.into()),
        Value::Relationship(rel.into()),
        path,
        Value::Point(Box::new(relate_core::PointValue {
            srid: 4326,
            x: 1.5,
            y: 2.5,
            z: Some(3.5),
        })),
        Value::Temporal(Box::new(relate::Temporal::Duration {
            months: 1,
            days: 2,
            nanos: 3_000_000_004,
        })),
        Value::Vector {
            coord: relate_model::VectorCoordKind::Int8,
            coords: relate_model::VectorCoords::Int(vec![-1, 0, 127].into()),
        },
        Value::Vector {
            coord: relate_model::VectorCoordKind::Int16,
            coords: relate_model::VectorCoords::Int(vec![-256, 1024].into()),
        },
        Value::Vector {
            coord: relate_model::VectorCoordKind::Int32,
            coords: relate_model::VectorCoords::Int(vec![-100_000, 100_000].into()),
        },
        Value::Vector {
            coord: relate_model::VectorCoordKind::Int64,
            coords: relate_model::VectorCoords::Int(vec![i64::MIN, i64::MAX].into()),
        },
        Value::Vector {
            coord: relate_model::VectorCoordKind::Float32,
            coords: relate_model::VectorCoords::F32(vec![1.5, -2.25].into()),
        },
        Value::Vector {
            coord: relate_model::VectorCoordKind::Float64,
            coords: relate_model::VectorCoords::F64(vec![1.5, -2.25].into()),
        },
        Value::Vector {
            coord: relate_model::VectorCoordKind::Float32,
            coords: relate_model::VectorCoords::Int(vec![1, -2].into()),
        },
        Value::Vector {
            coord: relate_model::VectorCoordKind::Float64,
            coords: relate_model::VectorCoords::Int(vec![3, -4].into()),
        },
        Value::Vector {
            coord: relate_model::VectorCoordKind::Float16,
            coords: relate_model::VectorCoords::F16(vec![0x3C00, 0xC000].into()),
        },
        Value::Vector {
            coord: relate_model::VectorCoordKind::BFloat16,
            coords: relate_model::VectorCoords::Bf16(vec![0x3F80, 0xC000].into()),
        },
    ];
    for codec in [
        ValueCodec::plain_44(),
        ValueCodec::at_5_4(relate::Namespace::Neo4j),
        ValueCodec::new(Dialect::V6_0, relate::Namespace::Neo4j),
    ] {
        let fields = row
            .iter()
            .map(|v| Pack::from_mdb(v, codec).unwrap())
            .collect();
        let expected = encode(&Pack::Struct {
            tag: 0x71,
            fields: vec![Pack::List(fields)],
        })
        .unwrap();
        let mut actual = Vec::new();
        codec.encode_record(&row, &mut actual).unwrap();
        assert_eq!(actual, expected);
    }
}

#[test]
#[ignore = "measurement probe: needs RELATE_STACK_PROBE_KIB, run by hand"]
fn stack_cost_probe() {
    let kib: usize = std::env::var("RELATE_STACK_PROBE_KIB")
        .expect("RELATE_STACK_PROBE_KIB")
        .parse()
        .expect("a number of KiB");
    relate_test_support::run_with_stack(kib * 1024, round_trip_at_the_cap);
}
