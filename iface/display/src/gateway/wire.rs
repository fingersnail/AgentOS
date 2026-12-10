//! Lossless browser encodings for the shared kernel types.

use alloc::{
    string::{String, ToString},
    vec::Vec,
};
use iface_kernel::Value;
use iface_object::{ObjectId, ObjectVersion};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

pub fn parse_id(text: &str) -> Option<ObjectId> {
    let (_, digits) = text.rsplit_once('_')?;
    if digits.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    ObjectId::parse(text)
}

pub fn parse_version(text: &str) -> Option<u64> {
    if text.is_empty()
        || !text.bytes().all(|b| b.is_ascii_digit())
        || (text.len() > 1 && text.starts_with('0'))
    {
        return None;
    }
    text.parse().ok()
}

pub mod id {
    use super::*;
    pub fn serialize<S: Serializer>(value: &ObjectId, serializer: S) -> Result<S::Ok, S::Error> {
        if value.kind.is_empty() {
            return Err(serde::ser::Error::custom("empty object kind"));
        }
        serializer.collect_str(value)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ObjectId, D::Error> {
        parse_id(&String::deserialize(deserializer)?)
            .ok_or_else(|| D::Error::custom("invalid object ID"))
    }
}

mod unsigned {
    use super::*;
    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        parse_version(&String::deserialize(deserializer)?)
            .ok_or_else(|| D::Error::custom("invalid u64"))
    }
}

mod signed {
    use super::*;
    pub fn serialize<S: Serializer>(value: &i64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
        let text = String::deserialize(deserializer)?;
        let value: i64 = text.parse().map_err(D::Error::custom)?;
        if value.to_string() != text {
            return Err(D::Error::custom("invalid i64"));
        }
        Ok(value)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ObjectVersion", deny_unknown_fields)]
pub struct Revision {
    #[serde(with = "id")]
    id: ObjectId,
    #[serde(with = "unsigned")]
    version: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(
    remote = "Value",
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum KernelValue {
    Unit,
    Bool(bool),
    #[serde(with = "unsigned")]
    U64(u64),
    #[serde(with = "signed")]
    I64(i64),
    Text(String),
    Bytes(Vec<u8>),
    #[serde(with = "id")]
    Object(ObjectId),
}

#[derive(Deserialize)]
pub struct Argument(#[serde(with = "KernelValue")] pub Value);

pub(crate) fn values<S: Serializer>(values: &[Value], serializer: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Borrowed<'a>(#[serde(with = "KernelValue")] &'a Value);
    serializer.collect_seq(values.iter().map(Borrowed))
}
