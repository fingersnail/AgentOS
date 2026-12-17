//! Deserialize JSON maps in input order. Sorting all keys before Python
//! sees a dict changes both iteration order and later dumps.
use super::*;
use V::*;
use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
struct Seed<'a, 'b>(&'a mut Vm<'b>, usize);
impl<'de> DeserializeSeed<'de> for Seed<'_, '_> {
    type Value = V;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<V, D::Error> {
        if self.1 > 24 {
            return Err(D::Error::custom("JSON depth"));
        }
        d.deserialize_any(self)
    }
}
impl<'de> Visitor<'de> for Seed<'_, '_> {
    type Value = V;
    fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("JSON value")
    }
    fn visit_unit<E: Error>(self) -> Result<V, E> {
        Ok(Nil)
    }
    fn visit_bool<E: Error>(self, x: bool) -> Result<V, E> {
        Ok(B(x))
    }
    fn visit_i64<E: Error>(self, x: i64) -> Result<V, E> {
        Ok(I(x))
    }
    fn visit_u64<E: Error>(self, x: u64) -> Result<V, E> {
        Ok(I(x
            .try_into()
            .map_err(|_| E::custom("integer out of range"))?))
    }
    fn visit_f64<E: Error>(self, x: f64) -> Result<V, E> {
        Ok(F(x))
    }
    fn visit_str<E: Error>(self, x: &str) -> Result<V, E> {
        self.0.charge(x.len()).map_err(E::custom)?;
        Ok(V::text(x))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<V, A::Error> {
        let mut values = vec![];
        while let Some(v) = seq.next_element_seed(Seed(self.0, self.1 + 1))? {
            limited(values.len() + 1, ITEMS).map_err(A::Error::custom)?;
            values.push(v)
        }
        self.0.list(values).map_err(A::Error::custom)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<V, A::Error> {
        let mut values: Vec<(V, V)> = vec![];
        let mut keys = BTreeMap::new();
        while let Some(k) = map.next_key::<String>()? {
            self.0.charge(k.len()).map_err(A::Error::custom)?;
            let v = map.next_value_seed(Seed(self.0, self.1 + 1))?;
            let key: Rc<str> = k.into();
            if let Some(&i) = keys.get(&key) {
                let i: usize = i;
                values[i].1 = v
            } else {
                limited(values.len() + 1, ITEMS).map_err(A::Error::custom)?;
                keys.insert(key.clone(), values.len());
                values.push((S(key), v))
            }
        }
        self.0.alloc(Object::Map(values)).map_err(A::Error::custom)
    }
}
pub(super) fn loads(vm: &mut Vm<'_>, b: &[u8]) -> R<V> {
    let mut d = serde_json::Deserializer::from_slice(b);
    let x = Seed(vm, 0)
        .deserialize(&mut d)
        .map_err(|e| format!("JSONDecodeError: {e}"))?;
    d.end().map_err(|_| "JSONDecodeError: trailing data")?;
    Ok(x)
}
