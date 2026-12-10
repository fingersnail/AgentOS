use alloc::alloc::AllocError;
use alloc::{boxed::Box, string::String, vec::Vec};
use core::{
    borrow::Borrow,
    cmp::Ordering,
    fmt,
    hash::{Hash, Hasher},
    ops::Deref,
    str,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// An owned object kind. Built-in kinds fit directly in the identity.
#[derive(Clone)]
pub struct ObjectKind(Storage);

// A full 23-byte name needs no length field. Both inline variants leave room
// for the enum discriminant in the space occupied by a String on 64-bit targets.
#[derive(Clone)]
enum Storage {
    Short { bytes: [u8; 22], len: u8 },
    Full([u8; 23]),
    Long(Box<str>),
}

impl Storage {
    fn inline(name: &str) -> Option<Self> {
        match name.len() {
            len @ 0..=22 => {
                let mut bytes = [0; 22];
                bytes[..len].copy_from_slice(name.as_bytes());
                Some(Self::Short {
                    bytes,
                    len: len as u8,
                })
            }
            23 => Some(Self::Full(name.as_bytes().try_into().unwrap())),
            _ => None,
        }
    }
}

impl ObjectKind {
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            Storage::Short { bytes, len } => &bytes[..usize::from(*len)],
            Storage::Full(bytes) => bytes,
            Storage::Long(name) => name.as_bytes(),
        }
    }

    pub fn as_str(&self) -> &str {
        match &self.0 {
            Storage::Long(name) => name,
            _ => str::from_utf8(self.as_bytes()).expect("object kind was constructed from str"),
        }
    }

    /// Heap bytes retained by this name, for object memory accounting.
    pub fn capacity(&self) -> usize {
        match &self.0 {
            Storage::Long(name) => name.len(),
            _ => 0,
        }
    }

    pub fn try_clone(&self) -> Result<Self, AllocError> {
        match &self.0 {
            Storage::Long(name) => {
                Box::<str>::try_clone_from_ref(name).map(|name| Self(Storage::Long(name)))
            }
            _ => Ok(self.clone()),
        }
    }
}

impl Default for ObjectKind {
    fn default() -> Self {
        "".into()
    }
}

impl From<&str> for ObjectKind {
    fn from(name: &str) -> Self {
        Self(Storage::inline(name).unwrap_or_else(|| Storage::Long(name.into())))
    }
}

impl From<String> for ObjectKind {
    fn from(name: String) -> Self {
        Self(Storage::inline(&name).unwrap_or_else(|| Storage::Long(name.into_boxed_str())))
    }
}

impl From<ObjectKind> for String {
    fn from(kind: ObjectKind) -> Self {
        match kind.0 {
            Storage::Long(name) => name.into(),
            _ => kind.as_str().into(),
        }
    }
}

impl Deref for ObjectKind {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for ObjectKind {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for ObjectKind {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for ObjectKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), f)
    }
}

impl fmt::Debug for ObjectKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl Hash for ObjectKind {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl PartialEq for ObjectKind {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}
impl Eq for ObjectKind {}

impl Ord for ObjectKind {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_bytes().cmp(other.as_bytes())
    }
}
impl PartialOrd for ObjectKind {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

macro_rules! compare_name {
    ($name:ty) => {
        impl PartialEq<$name> for ObjectKind {
            fn eq(&self, name: &$name) -> bool {
                self.as_bytes() == name.as_bytes()
            }
        }
        impl PartialEq<ObjectKind> for $name {
            fn eq(&self, kind: &ObjectKind) -> bool {
                kind == self
            }
        }
    };
}
compare_name!(str);
compare_name!(&str);
compare_name!(String);

impl Serialize for ObjectKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ObjectKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Name;
        impl de::Visitor<'_> for Name {
            type Value = ObjectKind;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a UTF-8 object kind")
            }
            fn visit_str<E: de::Error>(self, name: &str) -> Result<ObjectKind, E> {
                Ok(name.into())
            }
            fn visit_string<E: de::Error>(self, name: String) -> Result<ObjectKind, E> {
                Ok(name.into())
            }
            fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<ObjectKind, E> {
                str::from_utf8(bytes)
                    .map(ObjectKind::from)
                    .map_err(|_| E::invalid_value(de::Unexpected::Bytes(bytes), &self))
            }
            fn visit_byte_buf<E: de::Error>(self, bytes: Vec<u8>) -> Result<ObjectKind, E> {
                String::from_utf8(bytes)
                    .map(ObjectKind::from)
                    .map_err(|err| E::invalid_value(de::Unexpected::Bytes(err.as_bytes()), &self))
            }
        }
        deserializer.deserialize_string(Name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ObjectId;
    use std::collections::hash_map::DefaultHasher;

    fn hash<T: Hash>(value: &T) -> u64 {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn object_ids_preserve_identity_across_kind_storage_boundaries() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<ObjectKind>(), size_of::<String>());
        for name in [
            "",
            "a\0b",
            "0123456789012345678901",
            "01234567890123456789界",
            "012345678901234567890界",
            "a_user_defined_kind_that_needs_the_heap",
        ] {
            let owned = String::from(name);
            let id = ObjectId {
                kind: owned.clone().into(),
                random: u128::MAX - 3,
            };
            assert_eq!(id.kind, name);
            assert_eq!(owned, id.kind);
            assert_eq!(
                id.kind.capacity(),
                if name.len() <= 23 { 0 } else { name.len() }
            );
            let copy = id.try_clone().unwrap();
            assert_eq!(id, copy);
            assert_eq!(hash(&id), hash(&copy));
            assert_eq!(hash(&id.kind), hash(&name));
            assert_eq!(String::from(copy.kind), owned);
            let json = serde_json::to_vec(&id).unwrap();
            assert_eq!(serde_json::from_slice::<ObjectId>(&json).unwrap(), id);
            let binary = postcard::to_allocvec(&id).unwrap();
            assert_eq!(postcard::from_bytes::<ObjectId>(&binary).unwrap(), id);
            if !name.is_empty() {
                assert_eq!(ObjectId::parse(&alloc::format!("{id}")), Some(id));
            }
        }
    }

    #[test]
    fn order_depends_on_the_full_text_across_storage_boundaries() {
        let names = ["z", "a_long_name_that_lives_on_the_heap", "", "a", "ä"];
        for left in names {
            for right in names {
                assert_eq!(ObjectKind::from(left).cmp(&right.into()), left.cmp(right));
            }
        }
    }
}
