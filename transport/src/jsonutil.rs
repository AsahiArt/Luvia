// Copyright 2026 AsahiArt
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! JSON object parse that rejects duplicate keys. Invite and account replies
//! are small and untrusted; last-key-wins would let a repeated field hide the
//! real profile or the real error.

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use crate::error::TransportError;

pub(crate) fn parse_unique_json(bytes: &[u8]) -> Result<Value, TransportError> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let value = Value::deserialize(&mut deserializer)
        .map_err(|_| TransportError::io("json is not valid"))?;
    deserializer
        .end()
        .map_err(|_| TransportError::io("json is not valid"))?;
    // A second pass rejects duplicate keys anywhere in the tree. The value
    // above still last-wins; we refuse the whole document instead of using it.
    let mut checker = serde_json::Deserializer::from_slice(bytes);
    Unique::deserialize(&mut checker).map_err(|_| TransportError::io("json has duplicate keys"))?;
    Ok(value)
}

struct Unique;

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(UniqueVisitor)
    }
}

struct UniqueVisitor;

impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Unique;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("json without duplicate object keys")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Unique, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut keys = std::collections::HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(serde::de::Error::custom("duplicate object key"));
            }
            map.next_value::<Unique>()?;
        }
        Ok(Unique)
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Unique, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while sequence.next_element::<Unique>()?.is_some() {}
        Ok(Unique)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_i64<E>(self, _: i64) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_u64<E>(self, _: u64) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_f64<E>(self, _: f64) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_str<E>(self, _: &str) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_string<E>(self, _: String) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_none<E>(self) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_unit<E>(self) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_some<D>(self, deserializer: D) -> Result<Unique, D::Error>
    where
        D: Deserializer<'de>,
    {
        Unique::deserialize(deserializer)
    }
}
