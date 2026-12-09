//! A value of any deserializable type with every field filled: strings are non-empty, numbers
//! and flags non-zero, options and collections hold one element, structs get all their fields.

use serde::de::{
    DeserializeOwned, DeserializeSeed, Deserializer, EnumAccess, Error as _, IntoDeserializer,
    MapAccess, SeqAccess, VariantAccess, Visitor,
};
use serde::forward_to_deserialize_any;

type Error = serde::de::value::Error;

pub fn sample<T: DeserializeOwned>() -> T {
    make(Sample::default())
}

/// A sample whose strings name where they are: `Workspace.id`.
pub fn sample_named<T: DeserializeOwned>(permanent: bool) -> T {
    make(Sample {
        named: true,
        permanent,
        ..Sample::default()
    })
}

/// An argument of `method`: with `machine`'s ids, or plain when that is empty. A `+` at its end
/// makes workspaces' ids permanent.
pub fn sample_arg<T: DeserializeOwned>(
    machine: &'static str,
    method: &'static str,
    arg: &'static str,
) -> T {
    make(Sample {
        machine: machine.trim_end_matches('+'),
        argument: true,
        named: !machine.is_empty(),
        permanent: machine.ends_with('+'),
        at: Some((method, arg)),
        ..Sample::default()
    })
}

/// What a host that is asked with `machine`'s ids answers `method`.
pub fn sample_return<T: DeserializeOwned>(machine: &'static str, method: &'static str) -> T {
    make(Sample {
        named: !machine.is_empty(),
        permanent: machine.ends_with('+'),
        at: Some((method, "return")),
        ..Sample::default()
    })
}

fn make<T: DeserializeOwned>(s: Sample) -> T {
    T::deserialize(s).unwrap_or_else(|e| panic!("no sample of {}: {e}", std::any::type_name::<T>()))
}

#[derive(Clone, Copy, Default)]
struct Sample {
    depth: usize,
    named: bool,
    machine: &'static str,
    argument: bool,
    permanent: bool,
    /// The struct (or method) and the field (or argument) being sampled.
    at: Option<(&'static str, &'static str)>,
}

/// Recursive types stop here: deeper options and collections are empty.
const MAX_DEPTH: usize = 8;

impl Sample {
    fn inner(self) -> Self {
        Self {
            depth: self.depth + 1,
            ..self
        }
    }

    fn text(self) -> String {
        // Valid base64 too, for the fields that carry bytes.
        let plain = "sample++";
        let Some(at) = self.at.filter(|_| self.named) else {
            return plain.to_owned();
        };
        match at {
            ("Asset", _) => plain.to_owned(),
            (_, "surface") => "app".to_owned(),
            (owner, field) if self.argument => {
                crate::machine_ids::argument(self.machine, self.permanent, owner, field)
            }
            (owner, field) => crate::machine_ids::result(self.permanent, owner, field),
        }
    }

    fn one(self) -> usize {
        usize::from(self.depth < MAX_DEPTH)
    }
}

struct Items {
    from: Sample,
    /// The struct, empty for a map.
    owner: &'static str,
    keys: Vec<&'static str>,
    at: &'static str,
    left: usize,
}

/// Map keys; a flattened struct reads its fields from a map.
const KEYS: &[&str] = &["key", "workspaceId", "surface", "code", "id"];

impl<'de> SeqAccess<'de> for Items {
    type Error = Error;
    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        if self.left == 0 {
            return Ok(None);
        }
        self.left -= 1;
        seed.deserialize(self.from.inner()).map(Some)
    }
}

impl<'de> MapAccess<'de> for Items {
    type Error = Error;
    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        let Some(k) = self.keys.pop() else {
            return Ok(None);
        };
        self.at = k;
        seed.deserialize(k.into_deserializer()).map(Some)
    }
    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, Error> {
        seed.deserialize(Sample {
            at: Some((self.owner, self.at)),
            ..self.from.inner()
        })
    }
}

struct Variant(Sample, &'static str);

impl<'de> EnumAccess<'de> for Variant {
    type Error = Error;
    type Variant = Sample;
    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Sample), Error> {
        Ok((seed.deserialize(self.1.into_deserializer())?, self.0))
    }
}

impl<'de> VariantAccess<'de> for Sample {
    type Error = Error;
    fn unit_variant(self) -> Result<(), Error> {
        Ok(())
    }
    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Error> {
        seed.deserialize(self.inner())
    }
    fn tuple_variant<V: Visitor<'de>>(self, len: usize, v: V) -> Result<V::Value, Error> {
        self.deserialize_tuple(len, v)
    }
    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_struct("", fields, v)
    }
}

macro_rules! numbers {
    ($($de:ident $visit:ident $v:expr;)*) => {$(
        fn $de<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
            v.$visit($v)
        }
    )*};
}

impl<'de> Deserializer<'de> for Sample {
    type Error = Error;

    numbers! {
        deserialize_bool visit_bool true;
        deserialize_i8 visit_i8 3;
        deserialize_i16 visit_i16 3;
        deserialize_i32 visit_i32 3;
        deserialize_i64 visit_i64 1_700_000_000_000;
        deserialize_u8 visit_u8 3;
        deserialize_u16 visit_u16 403;
        deserialize_u32 visit_u32 3;
        deserialize_u64 visit_u64 3;
        deserialize_f32 visit_f32 1.1;
        deserialize_f64 visit_f64 0.1;
        deserialize_char visit_char 'x';
    }

    fn deserialize_str<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        v.visit_string(self.text())
    }
    fn deserialize_string<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        self.deserialize_str(v)
    }
    fn deserialize_any<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        self.deserialize_str(v)
    }
    fn deserialize_option<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        match self.one() {
            0 => v.visit_none(),
            _ => v.visit_some(self.inner()),
        }
    }
    fn deserialize_unit<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        v.visit_unit()
    }
    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        v: V,
    ) -> Result<V::Value, Error> {
        v.visit_newtype_struct(self)
    }
    fn deserialize_seq<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        self.deserialize_tuple(self.one(), v)
    }
    fn deserialize_tuple<V: Visitor<'de>>(self, left: usize, v: V) -> Result<V::Value, Error> {
        v.visit_seq(Items {
            from: self,
            owner: "",
            keys: Vec::new(),
            at: "",
            left,
        })
    }
    fn deserialize_map<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        let keys = match self.one() {
            0 => Vec::new(),
            _ if self.named => KEYS.to_vec(),
            _ => vec!["key"],
        };
        v.visit_map(Items {
            from: self,
            owner: "",
            keys,
            at: "",
            left: 0,
        })
    }
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        owner: &'static str,
        fields: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, Error> {
        v.visit_map(Items {
            from: self,
            owner,
            keys: fields.to_vec(),
            at: "",
            left: 0,
        })
    }
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, Error> {
        let last = variants
            .last()
            .ok_or_else(|| Error::custom(format!("{name} has no variants")))?;
        v.visit_enum(Variant(self, last))
    }
    fn deserialize_ignored_any<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        v.visit_unit()
    }

    forward_to_deserialize_any! { bytes byte_buf unit_struct tuple_struct identifier }
}
