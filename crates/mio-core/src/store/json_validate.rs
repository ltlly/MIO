use std::{borrow::Cow, collections::HashSet, fmt};

use anyhow::Result;
use mio_proxy::StreamedResponse;
use rusqlite::{Connection, functions::FunctionFlags, types::ValueRef};
use serde::{
    Deserialize, Deserializer,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
};

use crate::HttpVersion;

const SMALL_MAP_LINEAR_LIMIT: usize = 16;

struct UniqueJsonValue;

impl<'de> DeserializeSeed<'de> for UniqueJsonValue {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_any(UniqueJsonVisitor)
    }
}

struct UniqueJsonVisitor;

impl<'de> Visitor<'de> for UniqueJsonVisitor {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("valid JSON value with unique object keys")
    }

    fn visit_bool<E>(self, _v: bool) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _v: i64) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _v: u64) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _v: f64) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _v: &str) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
        while seq.next_element_seed(UniqueJsonValue)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<(), A::Error> {
        visit_unique_map(map)
    }
}

struct UniqueJsonObjectVisitor;

impl<'de> Visitor<'de> for UniqueJsonObjectVisitor {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("valid JSON object with unique keys")
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<(), A::Error> {
        visit_unique_map(map)
    }
}

struct BorrowedOrOwnedStr<'de>(Cow<'de, str>);

impl<'de: 'a, 'a> Deserialize<'de> for BorrowedOrOwnedStr<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct StrVisitor;
        impl<'de> Visitor<'de> for StrVisitor {
            type Value = BorrowedOrOwnedStr<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_borrowed_str<E>(self, v: &'de str) -> std::result::Result<Self::Value, E> {
                Ok(BorrowedOrOwnedStr(Cow::Borrowed(v)))
            }

            fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(BorrowedOrOwnedStr(Cow::Owned(v.to_owned())))
            }

            fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E> {
                Ok(BorrowedOrOwnedStr(Cow::Owned(v)))
            }
        }
        let BorrowedOrOwnedStr(cow) = deserializer.deserialize_str(StrVisitor)?;
        Ok(BorrowedOrOwnedStr(cow))
    }
}

fn visit_unique_map<'de, A: MapAccess<'de>>(mut map: A) -> std::result::Result<(), A::Error> {
    let mut small: Vec<Cow<'de, str>> = Vec::new();
    let mut large: Option<HashSet<Cow<'de, str>>> = None;
    while let Some(BorrowedOrOwnedStr(key)) = map.next_key::<BorrowedOrOwnedStr<'de>>()? {
        if let Some(set) = large.as_mut() {
            if !set.insert(key) {
                return Err(de::Error::custom("duplicate JSON key"));
            }
        } else {
            if small.iter().any(|existing| existing.as_ref() == key.as_ref()) {
                return Err(de::Error::custom("duplicate JSON key"));
            }
            if small.len() >= SMALL_MAP_LINEAR_LIMIT {
                let mut set = HashSet::with_capacity(small.len() * 2);
                for prev in small.drain(..) {
                    set.insert(prev);
                }
                set.insert(key);
                large = Some(set);
            } else {
                small.push(key);
            }
        }
        map.next_value_seed(UniqueJsonValue)?;
    }
    Ok(())
}

pub(in crate::store) fn is_valid_unique_json_object(bytes: &[u8], max_bytes: usize) -> bool {
    if bytes.len() > max_bytes {
        return false;
    }
    let mut de = serde_json::Deserializer::from_slice(bytes);
    if de.deserialize_any(UniqueJsonObjectVisitor).is_err() {
        return false;
    }
    de.end().is_ok()
}

pub(in crate::store) fn register_unique_json_function(connection: &Connection) -> Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    connection.create_scalar_function("mio_unique_json_object", 2, flags, |ctx| {
        let limit = usize::try_from(ctx.get::<i64>(1)?.max(0)).unwrap_or(0);
        let valid = match ctx.get_raw(0) {
            ValueRef::Blob(bytes) => is_valid_unique_json_object(bytes, limit),
            _ => false,
        };
        Ok(valid)
    })?;
    Ok(())
}

struct ValidatedStr;

impl<'de> Deserialize<'de> for ValidatedStr {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = ValidatedStr;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }
            fn visit_str<E>(self, _v: &str) -> std::result::Result<Self::Value, E> {
                Ok(ValidatedStr)
            }
        }
        deserializer.deserialize_str(V)
    }
}

struct ValidatedBytes;

impl<'de> Deserialize<'de> for ValidatedBytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = ValidatedBytes;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a byte sequence")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<u8>()?.is_some() {}
                Ok(ValidatedBytes)
            }
        }
        deserializer.deserialize_seq(V)
    }
}


pub(in crate::store) enum FlowSummaryClassification {
    NonProxy,
    Proxy {
        duplicate_key: bool,
        fields_valid: bool,
        response_bytes: u64,
    },
    InvalidSource,
}

struct TrackDupJsonValue<'a>(&'a mut bool);

impl<'de> DeserializeSeed<'de> for TrackDupJsonValue<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> std::result::Result<(), D::Error> {
        struct V<'a>(&'a mut bool);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_bool<E>(self, _: bool) -> std::result::Result<(), E> { Ok(()) }
            fn visit_i64<E>(self, _: i64) -> std::result::Result<(), E> { Ok(()) }
            fn visit_u64<E>(self, _: u64) -> std::result::Result<(), E> { Ok(()) }
            fn visit_f64<E>(self, _: f64) -> std::result::Result<(), E> { Ok(()) }
            fn visit_str<E>(self, _: &str) -> std::result::Result<(), E> { Ok(()) }
            fn visit_unit<E>(self) -> std::result::Result<(), E> { Ok(()) }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
                while seq.next_element_seed(TrackDupJsonValue(self.0))?.is_some() {}
                Ok(())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
                let mut small: Vec<Cow<'de, str>> = Vec::new();
                let mut large: Option<HashSet<Cow<'de, str>>> = None;
                while let Some(BorrowedOrOwnedStr(key)) = map.next_key::<BorrowedOrOwnedStr<'de>>()? {
                    if let Some(set) = large.as_mut() {
                        if !set.insert(key) {
                            *self.0 = true;
                        }
                    } else if small.iter().any(|k| k.as_ref() == key.as_ref()) {
                        *self.0 = true;
                    } else if small.len() >= SMALL_MAP_LINEAR_LIMIT {
                        let mut set = HashSet::with_capacity(small.len() * 2);
                        for prev in small.drain(..) {
                            set.insert(prev);
                        }
                        set.insert(key);
                        large = Some(set);
                    } else {
                        small.push(key);
                    }
                    map.next_value_seed(TrackDupJsonValue(self.0))?;
                }
                Ok(())
            }
        }
        deserializer.deserialize_any(V(self.0))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParsedSourceKind {
    Missing,
    Proxy,
    NonProxy,
    Invalid,
}

struct SourceFieldSeed<'a>(&'a mut bool);

impl<'de> DeserializeSeed<'de> for SourceFieldSeed<'_> {
    type Value = ParsedSourceKind;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error> {
        struct V<'a>(&'a mut bool);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ParsedSourceKind;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a flow source value")
            }
            fn visit_bool<E>(self, _: bool) -> std::result::Result<Self::Value, E> { Ok(ParsedSourceKind::Invalid) }
            fn visit_i64<E>(self, _: i64) -> std::result::Result<Self::Value, E> { Ok(ParsedSourceKind::Invalid) }
            fn visit_u64<E>(self, _: u64) -> std::result::Result<Self::Value, E> { Ok(ParsedSourceKind::Invalid) }
            fn visit_f64<E>(self, _: f64) -> std::result::Result<Self::Value, E> { Ok(ParsedSourceKind::Invalid) }
            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> { Ok(ParsedSourceKind::Invalid) }
            fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(match v {
                    "Proxy" => ParsedSourceKind::Proxy,
                    "Repeater" | "Intruder" | "Scanner" => ParsedSourceKind::NonProxy,
                    _ => ParsedSourceKind::Invalid,
                })
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element_seed(TrackDupJsonValue(self.0))?.is_some() {}
                Ok(ParsedSourceKind::Invalid)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self::Value, A::Error> {
                let mut count = 0usize;
                let mut plugin_str = false;
                let mut seen_small: Vec<Cow<'de, str>> = Vec::new();
                let mut seen_large: Option<HashSet<Cow<'de, str>>> = None;
                while let Some(BorrowedOrOwnedStr(key)) = map.next_key::<BorrowedOrOwnedStr<'de>>()? {
                    count += 1;
                    if !insert_unique_key(&mut seen_small, &mut seen_large, key.clone()) {
                        *self.0 = true;
                    }
                    if key.as_ref() == "Plugin" {
                        struct IsStr<'a>(&'a mut bool);
                        impl<'de> DeserializeSeed<'de> for IsStr<'_> {
                            type Value = bool;
                            fn deserialize<D: Deserializer<'de>>(self, d: D) -> std::result::Result<bool, D::Error> {
                                struct SV<'a>(&'a mut bool);
                                impl<'de> Visitor<'de> for SV<'_> {
                                    type Value = bool;
                                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("string") }
                                    fn visit_str<E>(self, _: &str) -> std::result::Result<bool, E> { Ok(true) }
                                    fn visit_bool<E>(self, _: bool) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_i64<E>(self, _: i64) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_u64<E>(self, _: u64) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_f64<E>(self, _: f64) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_unit<E>(self) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> std::result::Result<bool, A::Error> {
                                        while s.next_element_seed(TrackDupJsonValue(self.0))?.is_some() {}
                                        Ok(false)
                                    }
                                    fn visit_map<A: MapAccess<'de>>(self, m: A) -> std::result::Result<bool, A::Error> {
                                        TrackDupJsonValue(self.0).deserialize(de::value::MapAccessDeserializer::new(m))?;
                                        Ok(false)
                                    }
                                }
                                d.deserialize_any(SV(self.0))
                            }
                        }
                        plugin_str = map.next_value_seed(IsStr(self.0))?;
                    } else {
                        map.next_value_seed(TrackDupJsonValue(self.0))?;
                    }
                }
                if count == 1 && plugin_str {
                    Ok(ParsedSourceKind::NonProxy)
                } else {
                    Ok(ParsedSourceKind::Invalid)
                }
            }
        }
        deserializer.deserialize_any(V(self.0))
    }
}

struct AnyScalarCheck<'a> {
    dup: &'a mut bool,
}

enum ScalarKind {
    Str(String),
    Int(i64),
    Uint(u64),
    Null,
    Other,
}

impl<'de> DeserializeSeed<'de> for AnyScalarCheck<'_> {
    type Value = ScalarKind;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> std::result::Result<ScalarKind, D::Error> {
        struct V<'a>(&'a mut bool);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ScalarKind;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("a JSON value") }
            fn visit_str<E>(self, v: &str) -> std::result::Result<ScalarKind, E> { Ok(ScalarKind::Str(v.to_owned())) }
            fn visit_i64<E>(self, v: i64) -> std::result::Result<ScalarKind, E> { Ok(ScalarKind::Int(v)) }
            fn visit_u64<E>(self, v: u64) -> std::result::Result<ScalarKind, E> { Ok(ScalarKind::Uint(v)) }
            fn visit_unit<E>(self) -> std::result::Result<ScalarKind, E> { Ok(ScalarKind::Null) }
            fn visit_bool<E>(self, _: bool) -> std::result::Result<ScalarKind, E> { Ok(ScalarKind::Other) }
            fn visit_f64<E>(self, _: f64) -> std::result::Result<ScalarKind, E> { Ok(ScalarKind::Other) }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<ScalarKind, A::Error> {
                while seq.next_element_seed(TrackDupJsonValue(self.0))?.is_some() {}
                Ok(ScalarKind::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, m: A) -> std::result::Result<ScalarKind, A::Error> {
                TrackDupJsonValue(self.0).deserialize(de::value::MapAccessDeserializer::new(m))?;
                Ok(ScalarKind::Other)
            }
        }
        deserializer.deserialize_any(V(self.dup))
    }
}

pub(in crate::store) fn classify_and_validate_flow_summary(
    bytes: &[u8],
    max_bytes: usize,
    expected_id: &str,
    expected_started: i64,
) -> FlowSummaryClassification {
    if bytes.len() > max_bytes {
        return FlowSummaryClassification::InvalidSource;
    }
    struct SummaryVisitor<'a> {
        expected_id: &'a str,
        expected_started: i64,
    }
    impl<'de> Visitor<'de> for SummaryVisitor<'_> {
        type Value = FlowSummaryClassification;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a flow summary JSON object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self::Value, A::Error> {
            let mut small: Vec<Cow<'de, str>> = Vec::new();
            let mut large: Option<HashSet<Cow<'de, str>>> = None;
            let mut dup_any = false;
            let mut source_count = 0usize;
            let mut source_kind = ParsedSourceKind::Missing;
            let mut id_ok = false;
            let mut method_ok = false;
            let mut url_ok = false;
            let mut started_ok = false;
            let mut status_ok = false;
            let mut response_bytes: Option<u64> = None;
            while let Some(BorrowedOrOwnedStr(key)) = map.next_key::<BorrowedOrOwnedStr<'de>>()? {
                let is_dup = if let Some(set) = large.as_mut() {
                    !set.insert(key.clone())
                } else if small.iter().any(|k| k.as_ref() == key.as_ref()) {
                    true
                } else {
                    if small.len() >= SMALL_MAP_LINEAR_LIMIT {
                        let mut set = HashSet::with_capacity(small.len() * 2);
                        for prev in small.drain(..) {
                            set.insert(prev);
                        }
                        set.insert(key.clone());
                        large = Some(set);
                    } else {
                        small.push(key.clone());
                    }
                    false
                };
                if is_dup {
                    dup_any = true;
                }
                match key.as_ref() {
                    "source" => {
                        source_count += 1;
                        let kind = map.next_value_seed(SourceFieldSeed(&mut dup_any))?;
                        source_kind = kind;
                    }
                    "id" => match map.next_value_seed(AnyScalarCheck { dup: &mut dup_any })? {
                        ScalarKind::Str(s) => id_ok = s == self.expected_id,
                        _ => id_ok = false,
                    },
                    "method" => {
                        struct IsStr<'a>(&'a mut bool);
                        impl<'de> DeserializeSeed<'de> for IsStr<'_> {
                            type Value = bool;
                            fn deserialize<D: Deserializer<'de>>(self, d: D) -> std::result::Result<bool, D::Error> {
                                struct V<'a>(&'a mut bool);
                                impl<'de> Visitor<'de> for V<'_> {
                                    type Value = bool;
                                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("string") }
                                    fn visit_str<E>(self, _: &str) -> std::result::Result<bool, E> { Ok(true) }
                                    fn visit_bool<E>(self, _: bool) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_i64<E>(self, _: i64) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_u64<E>(self, _: u64) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_f64<E>(self, _: f64) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_unit<E>(self) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> std::result::Result<bool, A::Error> {
                                        while s.next_element_seed(TrackDupJsonValue(self.0))?.is_some() {}
                                        Ok(false)
                                    }
                                    fn visit_map<A: MapAccess<'de>>(self, m: A) -> std::result::Result<bool, A::Error> {
                                        TrackDupJsonValue(self.0).deserialize(de::value::MapAccessDeserializer::new(m))?;
                                        Ok(false)
                                    }
                                }
                                d.deserialize_any(V(self.0))
                            }
                        }
                        method_ok = map.next_value_seed(IsStr(&mut dup_any))?;
                    }
                    "url" => {
                        struct IsStr<'a>(&'a mut bool);
                        impl<'de> DeserializeSeed<'de> for IsStr<'_> {
                            type Value = bool;
                            fn deserialize<D: Deserializer<'de>>(self, d: D) -> std::result::Result<bool, D::Error> {
                                struct V<'a>(&'a mut bool);
                                impl<'de> Visitor<'de> for V<'_> {
                                    type Value = bool;
                                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("string") }
                                    fn visit_str<E>(self, _: &str) -> std::result::Result<bool, E> { Ok(true) }
                                    fn visit_bool<E>(self, _: bool) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_i64<E>(self, _: i64) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_u64<E>(self, _: u64) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_f64<E>(self, _: f64) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_unit<E>(self) -> std::result::Result<bool, E> { Ok(false) }
                                    fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> std::result::Result<bool, A::Error> {
                                        while s.next_element_seed(TrackDupJsonValue(self.0))?.is_some() {}
                                        Ok(false)
                                    }
                                    fn visit_map<A: MapAccess<'de>>(self, m: A) -> std::result::Result<bool, A::Error> {
                                        TrackDupJsonValue(self.0).deserialize(de::value::MapAccessDeserializer::new(m))?;
                                        Ok(false)
                                    }
                                }
                                d.deserialize_any(V(self.0))
                            }
                        }
                        url_ok = map.next_value_seed(IsStr(&mut dup_any))?;
                    }
                    "started_unix_ms" => match map.next_value_seed(AnyScalarCheck { dup: &mut dup_any })? {
                        ScalarKind::Int(v) => started_ok = v == self.expected_started,
                        ScalarKind::Uint(v) => started_ok = i64::try_from(v).ok() == Some(self.expected_started),
                        _ => started_ok = false,
                    },
                    "status" => match map.next_value_seed(AnyScalarCheck { dup: &mut dup_any })? {
                        ScalarKind::Null => status_ok = true,
                        ScalarKind::Int(v) => status_ok = (100..=999).contains(&v),
                        ScalarKind::Uint(v) => status_ok = (100..=999).contains(&v),
                        _ => status_ok = false,
                    },
                    "response_bytes" => match map.next_value_seed(AnyScalarCheck { dup: &mut dup_any })? {
                        ScalarKind::Uint(v) if v <= i64::MAX as u64 => response_bytes = Some(v),
                        ScalarKind::Int(v) if v >= 0 => response_bytes = Some(v as u64),
                        _ => response_bytes = None,
                    },
                    _ => {
                        map.next_value_seed(TrackDupJsonValue(&mut dup_any))?;
                    }
                }
            }
            if source_count != 1 || matches!(source_kind, ParsedSourceKind::Missing | ParsedSourceKind::Invalid) {
                return Ok(FlowSummaryClassification::InvalidSource);
            }
            if source_kind == ParsedSourceKind::NonProxy {
                return Ok(FlowSummaryClassification::NonProxy);
            }
            let fields_valid = id_ok
                && method_ok
                && url_ok
                && started_ok
                && status_ok
                && response_bytes.is_some();
            Ok(FlowSummaryClassification::Proxy {
                duplicate_key: dup_any,
                fields_valid,
                response_bytes: response_bytes.unwrap_or(0),
            })
        }
    }
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let Ok(classification) = de.deserialize_any(SummaryVisitor {
        expected_id,
        expected_started,
    }) else {
        return FlowSummaryClassification::InvalidSource;
    };
    if de.end().is_err() {
        return FlowSummaryClassification::InvalidSource;
    }
    classification
}

pub(in crate::store) struct ParsedRequestHead {
    pub method: String,
    pub url: String,
    pub capture_number: Option<u64>,
}

pub(in crate::store) struct ParsedResponseHead {
    pub status: u16,
    pub content_type: Option<Vec<u8>>,
}

struct CaptureContentTypeHeader<'a> {
    content_type: &'a mut Option<Vec<u8>>,
    dup_key: &'a mut bool,
}

impl<'de> DeserializeSeed<'de> for CaptureContentTypeHeader<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> std::result::Result<(), D::Error> {
        struct V<'a>(&'a mut Option<Vec<u8>>, &'a mut bool);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("struct Header")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
                let BorrowedOrOwnedStr(name) = seq
                    .next_element::<BorrowedOrOwnedStr<'de>>()? 
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                if self.0.is_none() && name.eq_ignore_ascii_case("content-type") {
                    let value: Vec<u8> = seq
                        .next_element()?
                        .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                    *self.0 = Some(value);
                } else {
                    let _: ValidatedBytes = seq
                        .next_element()?
                        .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                }
                Ok(())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
                let mut saw_name = false;
                let mut saw_value = false;
                let mut is_ct = false;
                let mut pending_value: Option<Vec<u8>> = None;
                let mut unknown_small: Vec<Cow<'de, str>> = Vec::new();
                let mut unknown_large: Option<HashSet<Cow<'de, str>>> = None;
                while let Some(BorrowedOrOwnedStr(key)) = map.next_key::<BorrowedOrOwnedStr<'de>>()? {
                    match key.as_ref() {
                        "name" => {
                            if saw_name {
                                *self.1 = true;
                                return Err(de::Error::duplicate_field("name"));
                            }
                            let BorrowedOrOwnedStr(name) = map.next_value::<BorrowedOrOwnedStr<'de>>()?;
                            is_ct = self.0.is_none() && name.eq_ignore_ascii_case("content-type");
                            saw_name = true;
                        }
                        "value" => {
                            if saw_value {
                                *self.1 = true;
                                return Err(de::Error::duplicate_field("value"));
                            }
                            if is_ct || (!saw_name && self.0.is_none()) {
                                let value: Vec<u8> = map.next_value()?;
                                pending_value = Some(value);
                            } else {
                                let _: ValidatedBytes = map.next_value()?;
                            }
                            saw_value = true;
                        }
                        _ => {
                            if !insert_unique_key(&mut unknown_small, &mut unknown_large, key) {
                                *self.1 = true;
                            }
                            map.next_value_seed(TrackDupJsonValue(self.1))?;
                        }
                    }
                }
                if !saw_name {
                    return Err(de::Error::missing_field("name"));
                }
                if !saw_value {
                    return Err(de::Error::missing_field("value"));
                }
                if is_ct {
                    *self.0 = pending_value;
                }
                Ok(())
            }
        }
        deserializer.deserialize_struct("Header", &["name", "value"], V(self.content_type, self.dup_key))
    }
}

struct StrictValidatedHeader<'a>(&'a mut bool);

impl<'de> DeserializeSeed<'de> for StrictValidatedHeader<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> std::result::Result<(), D::Error> {
        let mut ignored_ct = Some(Vec::new());
        CaptureContentTypeHeader {
            content_type: &mut ignored_ct,
            dup_key: self.0,
        }
        .deserialize(deserializer)
    }
}

struct StrictValidatedHeaders<'a> {
    capture_ct: Option<&'a mut Option<Vec<u8>>>,
    dup_key: &'a mut bool,
}

impl<'de> DeserializeSeed<'de> for StrictValidatedHeaders<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> std::result::Result<(), D::Error> {
        struct V<'a>(Option<&'a mut Option<Vec<u8>>>, &'a mut bool);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a sequence of headers")
            }
            fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> std::result::Result<(), A::Error> {
                if let Some(ct) = self.0.as_mut() {
                    while seq
                        .next_element_seed(CaptureContentTypeHeader {
                            content_type: ct,
                            dup_key: self.1,
                        })?
                        .is_some()
                    {}
                } else {
                    while seq
                        .next_element_seed(StrictValidatedHeader(self.1))?
                        .is_some()
                    {}
                }
                Ok(())
            }
        }
        deserializer.deserialize_seq(V(self.capture_ct, self.dup_key))
    }
}

fn insert_unique_key<'de>(
    small: &mut Vec<Cow<'de, str>>,
    large: &mut Option<HashSet<Cow<'de, str>>>,
    key: Cow<'de, str>,
) -> bool {
    if let Some(set) = large.as_mut() {
        set.insert(key)
    } else if small.iter().any(|k| k.as_ref() == key.as_ref()) {
        false
    } else if small.len() >= SMALL_MAP_LINEAR_LIMIT {
        let mut set = HashSet::with_capacity(small.len() * 2);
        for prev in small.drain(..) {
            set.insert(prev);
        }
        set.insert(key);
        *large = Some(set);
        true
    } else {
        small.push(key);
        true
    }
}

pub(in crate::store) fn validate_and_parse_request_head(
    bytes: &[u8],
    max_bytes: usize,
) -> Result<ParsedRequestHead> {
    if bytes.len() > max_bytes {
        anyhow::bail!("HTTP 历史原始消息头缺失、损坏或包含重复字段");
    }
    let mut dup_key = false;
    struct ReqVisitor<'a>(&'a mut bool);
    impl<'de> Visitor<'de> for ReqVisitor<'_> {
        type Value = ParsedRequestHead;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("request head JSON object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self::Value, A::Error> {
            let mut small = Vec::new();
            let mut large = None;
            let mut method: Option<String> = None;
            let mut url: Option<String> = None;
            let mut version_ok = false;
            let mut headers_ok = false;
            let mut trailers_ok = false;
            let mut capture_number: Option<u64> = None;
            while let Some(BorrowedOrOwnedStr(key)) = map.next_key::<BorrowedOrOwnedStr<'de>>()? {
                if !insert_unique_key(&mut small, &mut large, key.clone()) {
                    *self.0 = true;
                    return Err(de::Error::custom("duplicate JSON key"));
                }
                match key.as_ref() {
                    "method" => {
                        let BorrowedOrOwnedStr(v) = map.next_value::<BorrowedOrOwnedStr<'de>>()?;
                        method = Some(v.into_owned());
                    }
                    "url" => {
                        let BorrowedOrOwnedStr(v) = map.next_value::<BorrowedOrOwnedStr<'de>>()?;
                        url = Some(v.into_owned());
                    }
                    "version" => {
                        let _: HttpVersion = map.next_value()?;
                        version_ok = true;
                    }
                    "headers" => {
                        map.next_value_seed(StrictValidatedHeaders {
                            capture_ct: None,
                            dup_key: self.0,
                        })?;
                        headers_ok = true;
                    }
                    "trailers" => {
                        map.next_value_seed(StrictValidatedHeaders {
                            capture_ct: None,
                            dup_key: self.0,
                        })?;
                        trailers_ok = true;
                    }
                    "has_params" | "params_known" | "time_known" => {
                        let _: Option<bool> = map.next_value()?;
                    }
                    "params_error" | "remote_ip" => {
                        let _: Option<ValidatedStr> = map.next_value()?;
                    }
                    "capture_number" => {
                        capture_number = map.next_value()?;
                    }
                    _ => {
                        map.next_value_seed(TrackDupJsonValue(self.0))?;
                    }
                }
            }
            let method = method.ok_or_else(|| de::Error::missing_field("method"))?;
            let url = url.ok_or_else(|| de::Error::missing_field("url"))?;
            if !version_ok {
                return Err(de::Error::missing_field("version"));
            }
            if !headers_ok {
                return Err(de::Error::missing_field("headers"));
            }
            if !trailers_ok {
                return Err(de::Error::missing_field("trailers"));
            }
            Ok(ParsedRequestHead {
                method,
                url,
                capture_number,
            })
        }
    }
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let head = match de.deserialize_map(ReqVisitor(&mut dup_key)) {
        Ok(head) if !dup_key && de.end().is_ok() => head,
        _ => {
            if dup_key || !is_valid_unique_json_object(bytes, max_bytes) {
                anyhow::bail!("HTTP 历史原始消息头缺失、损坏或包含重复字段");
            }
            anyhow::bail!("HTTP 历史原始请求头结构无效");
        }
    };
    anyhow::ensure!(
        crate::http::token(head.method.as_bytes()) && !head.url.is_empty(),
        "HTTP 历史原始请求方法或 URL 无效"
    );
    Ok(head)
}

pub(in crate::store) fn validate_and_parse_response_head(
    bytes: &[u8],
    max_bytes: usize,
    capture_content_type: bool,
) -> Result<ParsedResponseHead> {
    if bytes.len() > max_bytes {
        anyhow::bail!("HTTP 历史原始消息头缺失、损坏或包含重复字段");
    }
    let mut dup_key = false;
    struct RespVisitor<'a> {
        dup_key: &'a mut bool,
        capture_content_type: bool,
    }
    impl<'de> Visitor<'de> for RespVisitor<'_> {
        type Value = (ParsedResponseHead, Option<StreamedResponse>);
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("response head JSON object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self::Value, A::Error> {
            let mut small = Vec::new();
            let mut large = None;
            let mut status: Option<u16> = None;
            let mut version_ok = false;
            let mut headers_ok = false;
            let mut trailers_ok = false;
            let mut content_type: Option<Vec<u8>> = None;
            let mut stream: Option<StreamedResponse> = None;
            while let Some(BorrowedOrOwnedStr(key)) = map.next_key::<BorrowedOrOwnedStr<'de>>()? {
                if !insert_unique_key(&mut small, &mut large, key.clone()) {
                    *self.dup_key = true;
                    return Err(de::Error::custom("duplicate JSON key"));
                }
                match key.as_ref() {
                    "status" => {
                        status = Some(map.next_value()?);
                    }
                    "version" => {
                        let _: HttpVersion = map.next_value()?;
                        version_ok = true;
                    }
                    "headers" => {
                        map.next_value_seed(StrictValidatedHeaders {
                            capture_ct: self.capture_content_type.then_some(&mut content_type),
                            dup_key: self.dup_key,
                        })?;
                        headers_ok = true;
                    }
                    "trailers" => {
                        map.next_value_seed(StrictValidatedHeaders {
                            capture_ct: None,
                            dup_key: self.dup_key,
                        })?;
                        trailers_ok = true;
                    }
                    "stream" => {
                        stream = map.next_value()?;
                    }
                    "reason_phrase" => {
                        let _: Option<ValidatedBytes> = map.next_value()?;
                    }
                    "body_bytes" => {
                        let _: Option<u64> = map.next_value()?;
                    }
                    "mime_type" | "title" | "title_error" => {
                        let _: Option<ValidatedStr> = map.next_value()?;
                    }
                    "response_received_ms" => {
                        let _: Option<u64> = map.next_value()?;
                    }
                    _ => {
                        map.next_value_seed(TrackDupJsonValue(self.dup_key))?;
                    }
                }
            }
            let status = status.ok_or_else(|| de::Error::missing_field("status"))?;
            if !version_ok {
                return Err(de::Error::missing_field("version"));
            }
            if !headers_ok {
                return Err(de::Error::missing_field("headers"));
            }
            if !trailers_ok {
                return Err(de::Error::missing_field("trailers"));
            }
            Ok((
                ParsedResponseHead {
                    status,
                    content_type,
                },
                stream,
            ))
        }
    }
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let (head, stream) = match de.deserialize_map(RespVisitor {
        dup_key: &mut dup_key,
        capture_content_type,
    }) {
        Ok(pair) if !dup_key && de.end().is_ok() => pair,
        _ => {
            if dup_key || !is_valid_unique_json_object(bytes, max_bytes) {
                anyhow::bail!("HTTP 历史原始消息头缺失、损坏或包含重复字段");
            }
            anyhow::bail!("HTTP 历史原始响应头结构无效");
        }
    };
    if stream.is_some() && !is_valid_unique_json_object(bytes, max_bytes) {
        anyhow::bail!("HTTP 历史原始消息头缺失、损坏或包含重复字段");
    }
    anyhow::ensure!(
        (100..=999).contains(&head.status),
        "HTTP 历史原始响应状态码无效"
    );
    if let Some(stream) = stream {
        stream.validate()?;
    }
    Ok(head)
}

pub(in crate::store) fn validate_request_head_blob(bytes: &[u8], max_bytes: usize) -> Result<()> {
    validate_and_parse_request_head(bytes, max_bytes).map(|_| ())
}

pub(in crate::store) fn validate_response_head_blob(bytes: &[u8], max_bytes: usize) -> Result<()> {
    validate_and_parse_response_head(bytes, max_bytes, false).map(|_| ())
}
