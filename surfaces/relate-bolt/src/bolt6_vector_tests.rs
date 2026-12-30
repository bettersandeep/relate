//! The 6.0 `Vector` and `UnsupportedType` structures (ADR-1018 decision 9):
//! a vector result is the `0x56` structure with a one-byte element-type
//! marker and the big-endian payload the live probe captured; an inbound
//! vector parameter decodes back to the engine value at every wire element
//! type; a UUID — a type this dialect cannot carry — is the `0x3F`
//! structure the probe recorded. 4.4 and 5.4 keep their string forms and
//! neither structure exists there.

use crate::dialect::Dialect;
use crate::packstream::{decode, decode_message, encode, DecodeError, DecodeLimit, Pack};
use crate::param_structs::{params_to_map, struct_to_value, ParamPath};
use crate::value_codec::ValueCodec;
use crate::value_structs::{
    VECTOR, VECTOR_FLOAT32, VECTOR_FLOAT64, VECTOR_INT16, VECTOR_INT32, VECTOR_INT64, VECTOR_INT8,
};
use relate::Value;
use relate_model::{VectorCoordKind, VectorCoords};

/// Encode `value` under `dialect`.
fn encode_at(value: &Value, dialect: Dialect) -> Pack {
    Pack::from_mdb(value, ValueCodec::new(dialect, relate::Namespace::Neo4j)).unwrap()
}

/// Decode a structure back through the ADR-0177 parameter decoder.
fn decode_at(pack: &Pack, dialect: Dialect) -> Result<Value, String> {
    let Pack::Struct { tag, fields } = pack else {
        panic!("expected a structure, got {pack:?}");
    };
    struct_to_value(*tag, fields, &ParamPath::param("v"), dialect)
}

/// The probe's vector bytes, field for field: `B2 56 CC 01 C6 CC 0C` and
/// the three FLOAT32 elements big-endian.
const PROBE_VECTOR_BYTES: [u8; 19] = [
    0xB2, 0x56, 0xCC, 0x01, 0xC6, 0xCC, 0x0C, 0x3F, 0x80, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x40,
    0x40, 0x00, 0x00,
];

/// A FLOAT32 vector result is the probe's `0x56` structure on the wire, and
/// the probe's bytes decode back to the same engine value.
#[test]
fn bolt6_vector_is_the_0x56_structure_on_the_wire() {
    let value = Value::vector(
        VectorCoordKind::Float32,
        VectorCoords::from_f32(vec![1.0f32, 2.0, 3.0]),
    );
    let pack = encode_at(&value, Dialect::at_6_0());
    assert_eq!(encode(&pack).unwrap(), PROBE_VECTOR_BYTES);

    let from_probe = decode(&PROBE_VECTOR_BYTES).unwrap();
    assert_eq!(decode_at(&from_probe, Dialect::at_6_0()).unwrap(), value);
}

/// Every wire element type round-trips through the structure, under its own
/// marker byte (the element's PackStream scalar marker) and big-endian
/// payload.
#[test]
fn bolt6_vector_round_trips_every_wire_element_type() {
    let cases: [(VectorCoordKind, VectorCoords, u8); 6] = [
        (
            VectorCoordKind::Float64,
            VectorCoords::from_f64(vec![1.5f64, -2.0]),
            VECTOR_FLOAT64,
        ),
        (
            VectorCoordKind::Float32,
            VectorCoords::from_f32(vec![0.25f32, 4.0]),
            VECTOR_FLOAT32,
        ),
        (
            VectorCoordKind::Int8,
            VectorCoords::from_int(vec![i64::from(i8::MIN), i64::from(i8::MAX)]),
            VECTOR_INT8,
        ),
        (
            VectorCoordKind::Int16,
            VectorCoords::from_int(vec![i64::from(i16::MIN), i64::from(i16::MAX)]),
            VECTOR_INT16,
        ),
        (
            VectorCoordKind::Int32,
            VectorCoords::from_int(vec![i64::from(i32::MIN), i64::from(i32::MAX)]),
            VECTOR_INT32,
        ),
        (
            VectorCoordKind::Int64,
            VectorCoords::from_int(vec![i64::MIN, i64::MAX]),
            VECTOR_INT64,
        ),
    ];
    for (coord, coords, marker) in cases {
        let value = Value::vector(coord, coords);
        let pack = encode_at(&value, Dialect::at_6_0());
        let Pack::Struct { tag, fields } = &pack else {
            panic!("a vector is a structure, got {pack:?}");
        };
        assert_eq!(*tag, VECTOR, "{coord:?}");
        assert_eq!(fields[0], Pack::Bytes(vec![marker]), "{coord:?}");
        assert_eq!(decode_at(&pack, Dialect::at_6_0()), Ok(value), "{coord:?}");
    }
}

/// The half-width kinds have no wire type; their payload widens losslessly
/// to FLOAT32 under the FLOAT32 marker.
#[test]
fn bolt6_vector_half_width_kinds_widen_to_float32() {
    for value in [
        Value::vector(
            VectorCoordKind::Float16,
            VectorCoords::from_f16_bits(vec![0x3c00u16, 0xc000]),
        ),
        Value::vector(
            VectorCoordKind::BFloat16,
            VectorCoords::from_bf16_bits(vec![0x3f80u16, 0xc000]),
        ),
    ] {
        let pack = encode_at(&value, Dialect::at_6_0());
        let Pack::Struct { fields, .. } = &pack else {
            panic!("a vector is a structure, got {pack:?}");
        };
        assert_eq!(fields[0], Pack::Bytes(vec![VECTOR_FLOAT32]));
        assert_eq!(
            decode_at(&pack, Dialect::at_6_0()),
            Ok(Value::vector(
                VectorCoordKind::Float32,
                VectorCoords::from_f32(vec![1.0f32, -2.0])
            ))
        );
    }
}

/// A bad marker, a marker that is not one byte, a payload that is not a
/// whole number of elements, and a coordinate the kind cannot hold are all
/// path-qualified failures; the same structure at 4.4 and 5.4 stays an
/// unsupported tag, unchanged.
#[test]
fn bolt6_vector_bad_marker_and_short_data_are_rejected() {
    let vector_struct = |marker: Vec<u8>, data: Vec<u8>| Pack::Struct {
        tag: VECTOR,
        fields: vec![Pack::Bytes(marker), Pack::Bytes(data)],
    };
    let failures = [
        (
            vector_struct(vec![0x99], vec![]),
            "unknown Vector type marker 0x99",
        ),
        (
            vector_struct(vec![0xC6, 0xC6], vec![]),
            "has a 2-byte type marker, expected 1",
        ),
        (
            vector_struct(vec![VECTOR_FLOAT32], vec![0; 6]),
            "Vector data is 6 bytes, not a whole number of 4-byte elements",
        ),
        (
            vector_struct(vec![VECTOR_FLOAT32], f32::INFINITY.to_be_bytes().to_vec()),
            "non-finite FLOAT32 coordinate inf",
        ),
    ];
    for (pack, expected) in failures {
        let error = decode_at(&pack, Dialect::at_6_0()).unwrap_err();
        assert!(error.contains(expected), "{error} must name {expected}");
        assert!(
            error.starts_with("invalid parameter structure for $v"),
            "{error}"
        );
    }
    for dialect in [Dialect::plain_44(), Dialect::at_5_4()] {
        let error =
            decode_at(&vector_struct(vec![VECTOR_FLOAT32], vec![0; 4]), dialect).unwrap_err();
        assert_eq!(
            error, "unsupported parameter value for $v: Struct(0x56)",
            "{dialect:?}"
        );
    }
}

/// A UUID is the probe's `0x3F` UnsupportedType structure — name, the
/// minimum protocol version that would carry it, and an empty extra map.
#[test]
fn bolt6_unsupported_type_is_the_0x3f_structure() {
    let value = Value::Uuid(0x01a2_9e4f_fd30_78bc_9da1_2d26_c5b8_1a70);
    let pack = encode_at(&value, Dialect::at_6_0());
    assert_eq!(
        pack,
        Pack::Struct {
            tag: 0x3F,
            fields: vec![
                Pack::String("UUID".into()),
                Pack::Int(6),
                Pack::Int(1),
                Pack::Map(Vec::new()),
            ],
        }
    );
    assert_eq!(
        encode(&pack).unwrap(),
        vec![0xB4, 0x3F, 0x84, b'U', b'U', b'I', b'D', 0x06, 0x01, 0xA0]
    );
}

/// 4.4 and 5.4 still send the string forms: the vector literal and the
/// canonical hyphenated UUID.
#[test]
fn bolt6_44_and_54_keep_the_string_forms() {
    let vector = Value::vector(
        VectorCoordKind::Float32,
        VectorCoords::from_f32(vec![1.0f32, 2.0]),
    );
    let uuid = Value::Uuid(0x01a2_9e4f_fd30_78bc_9da1_2d26_c5b8_1a70);
    for dialect in [Dialect::plain_44(), Dialect::at_5_4()] {
        assert!(
            matches!(encode_at(&vector, dialect), Pack::String(_)),
            "a vector result keeps its string encoding at {dialect:?}"
        );
        assert_eq!(
            encode_at(&uuid, dialect),
            Pack::String("01a29e4f-fd30-78bc-9da1-2d26c5b81a70".into()),
            "{dialect:?}"
        );
    }
}

/// A vector parameter decodes through the RUN params entry at 6.0.
#[test]
fn bolt6_vector_parameters_decode() {
    let value = Value::vector(VectorCoordKind::Int16, VectorCoords::from_int(vec![-3, 7]));
    let pack = encode_at(&value, Dialect::at_6_0());
    let params = Pack::Map(vec![(Pack::String("emb".into()), pack)]);
    let decoded = params_to_map(&params, Dialect::at_6_0()).unwrap();
    assert_eq!(decoded.get("emb"), Some(&value));
}

/// The ADR-0579 decode budget charges a vector's payload: a `0x56` whose
/// data is the whole pre-auth limit is refused before it is converted.
#[test]
fn bolt6_vector_bytes_are_charged_to_the_decode_budget() {
    let mut message = vec![
        0xB2,
        0x56,
        0xCC,
        0x01,
        VECTOR_FLOAT32,
        0xCE,
        0x00,
        0x10,
        0x00,
        0x00,
    ];
    message.resize(message.len() + 1_048_576, 0);
    match decode_message(&message, DecodeLimit::PreAuth) {
        Err(DecodeError::BudgetExceeded { .. }) => {}
        other => panic!("a vector over the pre-auth budget is refused, got {other:?}"),
    }
}
