//! Bolt 4.4/5.4 temporal and spatial structures: their tags, shared with
//! the parameter decoders in `param_structs` (ADR-0177), and the
//! result-side encoders, the exact inverses of those decoders (temporal
//! ADR-0325, points ADR-0326, the `utc` patch ADR-0329, the 5.x forms
//! ADR-0484). The 6.0 `Vector` and `UnsupportedType` structures
//! (ADR-1018 decision 9) live here too.

use chrono::{Datelike, NaiveDateTime, NaiveTime, Timelike};
use relate::Temporal;
use relate_core::temporal::{civil_epoch_days, civil_epoch_seconds, ZonedParts};
use relate_core::PointValue;
use relate_model::{VectorCoordKind, VectorCoords};

use crate::dialect::Dialect;
use crate::packstream::{enc_float, enc_int, enc_len, enc_str, Pack};

/// Date `[days]`.
pub(crate) const DATE: u8 = 0x44;
/// Time `[nanoseconds of day, tz_offset_seconds]`.
pub(crate) const TIME: u8 = 0x54;
/// LocalTime `[nanoseconds of day]`.
pub(crate) const LOCAL_TIME: u8 = 0x74;
/// Legacy DateTime `[local epoch seconds, nanoseconds, tz_offset_seconds]`
/// — the 4.4 form; legacy at 5.x, where the UTC pair below is
/// unconditional (ADR-0484 decision 7).
pub(crate) const DATE_TIME: u8 = 0x46;
/// Legacy DateTimeZoneId `[local epoch seconds, nanoseconds, tz_id]` — the
/// 4.4 form; legacy at 5.x (ADR-0484 decision 7).
pub(crate) const DATE_TIME_ZONE_ID: u8 = 0x66;
/// DateTimeUTC `[UTC epoch seconds, nanoseconds, tz_offset_seconds]`, under
/// the `utc` patch at 4.4 and unconditionally at 5.x (ADR-0484 decision 7).
pub(crate) const DATE_TIME_UTC: u8 = 0x49;
/// DateTimeZoneIdUTC `[UTC epoch seconds, nanoseconds, tz_id]`, under the
/// `utc` patch at 4.4 and unconditionally at 5.x (ADR-0484 decision 7).
pub(crate) const DATE_TIME_ZONE_ID_UTC: u8 = 0x69;
/// LocalDateTime `[epoch seconds, nanoseconds]`.
pub(crate) const LOCAL_DATE_TIME: u8 = 0x64;
/// Duration `[months, days, seconds, nanoseconds]`.
pub(crate) const DURATION: u8 = 0x45;
/// Point2D `[srid, x, y]`.
pub(crate) const POINT_2D: u8 = 0x58;
/// Point3D `[srid, x, y, z]`.
pub(crate) const POINT_3D: u8 = 0x59;
/// Vector `[type marker: Bytes, data: Bytes]` (ADR-1018 decision 9) — the
/// 6.0 structure; 4.4 and 5.4 keep the string form.
pub(crate) const VECTOR: u8 = 0x56;
/// UnsupportedType `[name, minimum major, minimum minor, extra]`
/// (ADR-1018 decision 9) — the 6.0 answer for a value its dialect cannot
/// carry; 4.4 and 5.4 keep their string forms.
pub(crate) const UNSUPPORTED_TYPE: u8 = 0x3F;

/// The 6.0 Vector element-type markers (ADR-1018 decision 9): each is the
/// element's own PackStream scalar marker, the byte the drivers decode by.
pub(crate) const VECTOR_FLOAT64: u8 = 0xC1;
pub(crate) const VECTOR_FLOAT32: u8 = 0xC6;
pub(crate) const VECTOR_INT8: u8 = 0xC8;
pub(crate) const VECTOR_INT16: u8 = 0xC9;
pub(crate) const VECTOR_INT32: u8 = 0xCA;
pub(crate) const VECTOR_INT64: u8 = 0xCB;

pub(crate) const NANOS_PER_SECOND: i64 = 1_000_000_000;

/// A temporal result as its Bolt structure (ADR-0325). Under the `utc`
/// patch or on a 5.x connection a DateTime uses `0x49`/`0x69`
/// (ADR-0329, ADR-0484 decision 7) — read from `dialect` through
/// `Dialect::utc_datetime_structures`, the one derivation, so the two
/// wire directions can never disagree. A component that does
/// not fit a PackStream Int fails the encode, naming the structure.
pub(crate) fn temporal_pack(t: &Temporal, dialect: Dialect) -> Result<Pack, String> {
    Ok(match t {
        Temporal::Date(d) => date_pack(d.year().into(), d.month(), d.day())?,
        Temporal::CivilDate { year, month, day } => date_pack(*year, *month, *day)?,
        Temporal::Time { time, offset } => Pack::Struct {
            tag: TIME,
            fields: vec![Pack::Int(nanos_of_day(*time)), Pack::Int((*offset).into())],
        },
        Temporal::LocalTime(time) => Pack::Struct {
            tag: LOCAL_TIME,
            fields: vec![Pack::Int(nanos_of_day(*time))],
        },
        Temporal::LocalDateTime(local) => {
            let (seconds, nanos) = epoch_parts(*local);
            Pack::Struct {
                tag: LOCAL_DATE_TIME,
                fields: vec![Pack::Int(seconds), Pack::Int(nanos)],
            }
        }
        Temporal::CivilDateTime {
            year,
            month,
            day,
            time,
        } => {
            let seconds = civil_epoch_seconds(*year, *month, *day, *time);
            Pack::Struct {
                tag: LOCAL_DATE_TIME,
                fields: vec![
                    Pack::Int(fit(LOCAL_DATE_TIME, seconds)?),
                    Pack::Int(time.nanosecond().into()),
                ],
            }
        }
        // Both zoned representations (ADR-0683) emit through the one
        // packer, reading the engine's zoned facts — so no surface caller
        // reassembles what the engine's zoned view owns. `zoned_parts`
        // answers for exactly the two variants this arm matched (the
        // engine's one `kind_key` match keeps the two sets identical), so
        // the `Some` is the arm's own condition, stated rather than
        // re-derived.
        Temporal::DateTime { .. } | Temporal::CivilZoned(_) => {
            let parts = t
                .zoned_parts()
                .expect("the arm's variants are exactly the ones zoned_parts answers for");
            zoned_pack(parts, dialect)?
        }
        Temporal::Duration {
            months,
            days,
            nanos,
        } => {
            let per_second = i128::from(NANOS_PER_SECOND);
            Pack::Struct {
                tag: DURATION,
                fields: vec![
                    Pack::Int(*months),
                    Pack::Int(*days),
                    Pack::Int(fit(DURATION, nanos.div_euclid(per_second))?),
                    Pack::Int(fit(DURATION, nanos.rem_euclid(per_second))?),
                ],
            }
        }
    })
}

/// A point result as Point2D `0x58` or Point3D `0x59`, coordinates always
/// Floats (ADR-0326).
pub(crate) fn point_pack(p: &PointValue) -> Pack {
    let mut fields = vec![Pack::Int(p.srid.into()), Pack::Float(p.x), Pack::Float(p.y)];
    match p.z {
        None => Pack::Struct {
            tag: POINT_2D,
            fields,
        },
        Some(z) => {
            fields.push(Pack::Float(z));
            Pack::Struct {
                tag: POINT_3D,
                fields,
            }
        }
    }
}

/// A vector result as the 6.0 `0x56` structure (ADR-1018 decision 9): a
/// one-byte element-type marker and the big-endian element payload. The
/// half-width kinds have no wire type and widen losslessly to FLOAT32
/// (every binary16/bfloat16 is exactly an `f32`); an integer buffer
/// standing under a float kind (legal at full range, ADR-0706) takes that
/// kind's float payload.
pub(crate) fn vector_pack(coord: VectorCoordKind, coords: &VectorCoords) -> Pack {
    let (marker, data): (u8, Vec<u8>) = match coords {
        VectorCoords::Int(xs) => int_vector(coord, xs),
        VectorCoords::F32(xs) => (
            VECTOR_FLOAT32,
            xs.iter().flat_map(|f| f.to_be_bytes()).collect(),
        ),
        VectorCoords::F64(xs) => (
            VECTOR_FLOAT64,
            xs.iter().flat_map(|f| f.to_be_bytes()).collect(),
        ),
        VectorCoords::F16(_) | VectorCoords::Bf16(_) => (
            VECTOR_FLOAT32,
            (0..coords.len())
                .flat_map(|i| (coords.coord_f64(i) as f32).to_be_bytes())
                .collect(),
        ),
    };
    Pack::Struct {
        tag: VECTOR,
        fields: vec![Pack::Bytes(vec![marker]), Pack::Bytes(data)],
    }
}

/// The integer family's 6.0 payload: the kind's own width and marker for
/// the four integer kinds, or the float payload when an `Int` buffer stands
/// under a float kind.
fn int_vector(coord: VectorCoordKind, xs: &[i64]) -> (u8, Vec<u8>) {
    let mut data = Vec::with_capacity(xs.len() * 8);
    let marker = match coord {
        VectorCoordKind::Int8 => {
            push_int_be(&mut data, xs, 1);
            VECTOR_INT8
        }
        VectorCoordKind::Int16 => {
            push_int_be(&mut data, xs, 2);
            VECTOR_INT16
        }
        VectorCoordKind::Int32 => {
            push_int_be(&mut data, xs, 4);
            VECTOR_INT32
        }
        VectorCoordKind::Int64 => {
            push_int_be(&mut data, xs, 8);
            VECTOR_INT64
        }
        VectorCoordKind::Float16 | VectorCoordKind::BFloat16 | VectorCoordKind::Float32 => {
            return (
                VECTOR_FLOAT32,
                xs.iter().flat_map(|v| (*v as f32).to_be_bytes()).collect(),
            )
        }
        VectorCoordKind::Float64 => {
            return (
                VECTOR_FLOAT64,
                xs.iter().flat_map(|v| (*v as f64).to_be_bytes()).collect(),
            )
        }
    };
    (marker, data)
}

/// The low `width` bytes of each coordinate, big-endian — the kind's width
/// was validated when the coordinates were coerced, so nothing is dropped.
fn push_int_be(data: &mut Vec<u8>, xs: &[i64], width: usize) {
    for x in xs {
        data.extend_from_slice(&x.to_be_bytes()[8 - width..]);
    }
}

/// A value the dialect cannot carry as the 6.0 `0x3F` UnsupportedType
/// structure (ADR-1018 decision 9): the type's name, the minimum protocol
/// version that would carry it, and its extra map — empty for the one type
/// this dialect meets, a UUID, whose wire type 6.1 introduces.
pub(crate) fn unsupported_type_pack(name: &str, minimum: (i64, i64)) -> Pack {
    Pack::Struct {
        tag: UNSUPPORTED_TYPE,
        fields: vec![
            Pack::String(name.into()),
            Pack::Int(minimum.0),
            Pack::Int(minimum.1),
            Pack::Map(Vec::new()),
        ],
    }
}

/// The DateTime structure for either zoned representation (ADR-0683),
/// from the engine's one zoned view ([`ZonedParts`]): the already-classified
/// region decides offset-only vs zone id, and the dialect's UTC axis
/// decides the tag — the legacy forms carry the local wall clock, the UTC
/// forms the UTC instant. The instant arrives as wide epoch nanoseconds and
/// is split here, so no caller re-does the flooring: the wall clock is the
/// instant moved by the whole-second offset, exact in `i128`, and a
/// component outside `i64` is the out-of-range failure `fit` reports.
fn zoned_pack(parts: ZonedParts<'_>, dialect: Dialect) -> Result<Pack, String> {
    let ZonedParts {
        instant: instant_nanos,
        offset,
        region,
    } = parts;
    let utc_structures = dialect.utc_datetime_structures();
    let tag = match (region, utc_structures) {
        (None, false) => DATE_TIME,
        (Some(_), false) => DATE_TIME_ZONE_ID,
        (None, true) => DATE_TIME_UTC,
        (Some(_), true) => DATE_TIME_ZONE_ID_UTC,
    };
    let per_second = i128::from(NANOS_PER_SECOND);
    let (instant_seconds, nanos) = (
        instant_nanos.div_euclid(per_second),
        instant_nanos.rem_euclid(per_second),
    );
    // The legacy structures carry the local wall clock read as UTC; the
    // UTC structures carry the UTC instant itself.
    let seconds = if utc_structures {
        instant_seconds
    } else {
        instant_seconds + i128::from(offset)
    };
    // Offset-only zones carry the offset, IANA regions the zone id.
    let tz = match region {
        Some(region) => Pack::String(region.into()),
        None => Pack::Int(offset.into()),
    };
    Ok(Pack::Struct {
        tag,
        fields: vec![
            Pack::Int(fit(tag, seconds)?),
            Pack::Int(fit(tag, nanos)?),
            tz,
        ],
    })
}

/// Date `0x44`: days since 1970-01-01 by the engine's one proleptic
/// Gregorian count, for chrono and out-of-range civil dates alike.
fn date_pack(year: i64, month: u32, day: u32) -> Result<Pack, String> {
    let days = civil_epoch_days(year, month, day);
    Ok(Pack::Struct {
        tag: DATE,
        fields: vec![Pack::Int(fit(DATE, days)?)],
    })
}

/// Epoch seconds (floored) and the non-negative sub-second nanoseconds.
fn epoch_parts(dt: NaiveDateTime) -> (i64, i64) {
    let instant = dt.and_utc();
    (instant.timestamp(), instant.timestamp_subsec_nanos().into())
}

fn nanos_of_day(t: NaiveTime) -> i64 {
    i64::from(t.num_seconds_from_midnight()) * NANOS_PER_SECOND + i64::from(t.nanosecond())
}

/// A component as a PackStream Int, or the out-of-range failure.
fn fit(tag: u8, value: i128) -> Result<i64, String> {
    i64::try_from(value).map_err(|_| out_of_range(tag))
}

fn out_of_range(tag: u8) -> String {
    format!("temporal result does not fit Bolt structure 0x{tag:02X}: a component exceeds i64")
}

/// Direct PackStream byte encoding for a temporal result (zero `Pack` AST
/// allocation), byte-for-byte identical to `encode(&temporal_pack(t, dialect)?)`.
pub(crate) fn encode_temporal(
    t: &Temporal,
    dialect: Dialect,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    match t {
        Temporal::Date(d) => encode_date(d.year().into(), d.month(), d.day(), out),
        Temporal::CivilDate { year, month, day } => encode_date(*year, *month, *day, out),
        Temporal::Time { time, offset } => {
            out.push(0xB2);
            out.push(TIME);
            enc_int(nanos_of_day(*time), out);
            enc_int((*offset).into(), out);
            Ok(())
        }
        Temporal::LocalTime(time) => {
            out.push(0xB1);
            out.push(LOCAL_TIME);
            enc_int(nanos_of_day(*time), out);
            Ok(())
        }
        Temporal::LocalDateTime(local) => {
            let (seconds, nanos) = epoch_parts(*local);
            out.push(0xB2);
            out.push(LOCAL_DATE_TIME);
            enc_int(seconds, out);
            enc_int(nanos, out);
            Ok(())
        }
        Temporal::CivilDateTime {
            year,
            month,
            day,
            time,
        } => {
            let seconds = fit(
                LOCAL_DATE_TIME,
                civil_epoch_seconds(*year, *month, *day, *time),
            )?;
            out.push(0xB2);
            out.push(LOCAL_DATE_TIME);
            enc_int(seconds, out);
            enc_int(time.nanosecond().into(), out);
            Ok(())
        }
        Temporal::DateTime { .. } | Temporal::CivilZoned(_) => {
            let parts = t
                .zoned_parts()
                .expect("the arm's variants are exactly the ones zoned_parts answers for");
            encode_zoned(parts, dialect, out)
        }
        Temporal::Duration {
            months,
            days,
            nanos,
        } => {
            let per_second = i128::from(NANOS_PER_SECOND);
            let secs = fit(DURATION, nanos.div_euclid(per_second))?;
            let sub = fit(DURATION, nanos.rem_euclid(per_second))?;
            out.push(0xB4);
            out.push(DURATION);
            enc_int(*months, out);
            enc_int(*days, out);
            enc_int(secs, out);
            enc_int(sub, out);
            Ok(())
        }
    }
}

/// Direct PackStream byte encoding for a point result (zero `Pack` AST
/// allocation), byte-for-byte identical to `encode(&point_pack(p))`.
pub(crate) fn encode_point(p: &PointValue, out: &mut Vec<u8>) {
    match p.z {
        None => {
            out.push(0xB3);
            out.push(POINT_2D);
            enc_int(p.srid.into(), out);
            enc_float(p.x, out);
            enc_float(p.y, out);
        }
        Some(z) => {
            out.push(0xB4);
            out.push(POINT_3D);
            enc_int(p.srid.into(), out);
            enc_float(p.x, out);
            enc_float(p.y, out);
            enc_float(z, out);
        }
    }
}

/// Direct PackStream byte encoding for a 6.0 `0x56` Vector structure (zero
/// `Pack` AST allocation), byte-for-byte identical to
/// `encode(&vector_pack(coord, coords))`.
pub(crate) fn encode_vector(
    coord: VectorCoordKind,
    coords: &VectorCoords,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let (marker, byte_len) = match coords {
        VectorCoords::Int(xs) => match coord {
            VectorCoordKind::Int8 => (VECTOR_INT8, xs.len()),
            VectorCoordKind::Int16 => (VECTOR_INT16, xs.len().saturating_mul(2)),
            VectorCoordKind::Int32 => (VECTOR_INT32, xs.len().saturating_mul(4)),
            VectorCoordKind::Int64 => (VECTOR_INT64, xs.len().saturating_mul(8)),
            VectorCoordKind::Float16 | VectorCoordKind::BFloat16 | VectorCoordKind::Float32 => {
                (VECTOR_FLOAT32, xs.len().saturating_mul(4))
            }
            VectorCoordKind::Float64 => (VECTOR_FLOAT64, xs.len().saturating_mul(8)),
        },
        VectorCoords::F32(xs) => (VECTOR_FLOAT32, xs.len().saturating_mul(4)),
        VectorCoords::F64(xs) => (VECTOR_FLOAT64, xs.len().saturating_mul(8)),
        VectorCoords::F16(_) | VectorCoords::Bf16(_) => {
            (VECTOR_FLOAT32, coords.len().saturating_mul(4))
        }
    };
    out.push(0xB2);
    out.push(VECTOR);
    out.push(0xCC);
    out.push(0x01);
    out.push(marker);
    enc_len(out, byte_len, 0xCC, 0xCD, 0xCE)?;
    out.reserve(byte_len);
    match coords {
        VectorCoords::Int(xs) => match coord {
            VectorCoordKind::Int8 => push_int_be(out, xs, 1),
            VectorCoordKind::Int16 => push_int_be(out, xs, 2),
            VectorCoordKind::Int32 => push_int_be(out, xs, 4),
            VectorCoordKind::Int64 => push_int_be(out, xs, 8),
            VectorCoordKind::Float16 | VectorCoordKind::BFloat16 | VectorCoordKind::Float32 => {
                for v in xs.iter() {
                    out.extend_from_slice(&(*v as f32).to_be_bytes());
                }
            }
            VectorCoordKind::Float64 => {
                for v in xs.iter() {
                    out.extend_from_slice(&(*v as f64).to_be_bytes());
                }
            }
        },
        VectorCoords::F32(xs) => {
            for f in xs.iter() {
                out.extend_from_slice(&f.to_be_bytes());
            }
        }
        VectorCoords::F64(xs) => {
            for f in xs.iter() {
                out.extend_from_slice(&f.to_be_bytes());
            }
        }
        VectorCoords::F16(_) | VectorCoords::Bf16(_) => {
            for i in 0..coords.len() {
                out.extend_from_slice(&(coords.coord_f64(i) as f32).to_be_bytes());
            }
        }
    }
    Ok(())
}

/// Direct PackStream byte encoding for a 6.0 `0x3F` UnsupportedType structure
/// (zero `Pack` AST allocation), byte-for-byte identical to
/// `encode(&unsupported_type_pack(name, minimum))`.
pub(crate) fn encode_unsupported_type(
    name: &str,
    minimum: (i64, i64),
    out: &mut Vec<u8>,
) -> Result<(), String> {
    out.push(0xB4);
    out.push(UNSUPPORTED_TYPE);
    enc_str(name, out)?;
    enc_int(minimum.0, out);
    enc_int(minimum.1, out);
    out.push(0xA0);
    Ok(())
}

fn encode_zoned(parts: ZonedParts<'_>, dialect: Dialect, out: &mut Vec<u8>) -> Result<(), String> {
    let ZonedParts {
        instant: instant_nanos,
        offset,
        region,
    } = parts;
    let utc_structures = dialect.utc_datetime_structures();
    let tag = match (region, utc_structures) {
        (None, false) => DATE_TIME,
        (Some(_), false) => DATE_TIME_ZONE_ID,
        (None, true) => DATE_TIME_UTC,
        (Some(_), true) => DATE_TIME_ZONE_ID_UTC,
    };
    let per_second = i128::from(NANOS_PER_SECOND);
    let (instant_seconds, nanos) = (
        instant_nanos.div_euclid(per_second),
        instant_nanos.rem_euclid(per_second),
    );
    let seconds = if utc_structures {
        instant_seconds
    } else {
        instant_seconds + i128::from(offset)
    };
    let fitted_seconds = fit(tag, seconds)?;
    let fitted_nanos = fit(tag, nanos)?;
    out.push(0xB3);
    out.push(tag);
    enc_int(fitted_seconds, out);
    enc_int(fitted_nanos, out);
    match region {
        Some(region) => enc_str(region, out)?,
        None => enc_int(offset.into(), out),
    }
    Ok(())
}

fn encode_date(year: i64, month: u32, day: u32, out: &mut Vec<u8>) -> Result<(), String> {
    let days = fit(DATE, civil_epoch_days(year, month, day))?;
    out.push(0xB1);
    out.push(DATE);
    enc_int(days, out);
    Ok(())
}

#[cfg(test)]
#[path = "value_structs_tests.rs"]
mod tests;
