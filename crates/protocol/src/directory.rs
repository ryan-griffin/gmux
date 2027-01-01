//! JSON directories and program arguments use strings for UTF-8 and tagged bytes for other
//! Unix values.
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::path::{Path, PathBuf};

/// Apply the directory codec to a container element or a dynamic reply field.
pub struct Directory<T = PathBuf>(pub T);

impl<T: AsRef<Path>> Serialize for Directory<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize(self.0.as_ref(), serializer)
    }
}

impl<'de> Deserialize<'de> for Directory {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize(deserializer).map(Self)
    }
}

#[inline]
pub fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(serde::ser::Error::custom("Value contains NUL"));
    }
    if let Some(text) = path.to_str() {
        return serializer.serialize_str(text);
    }
    #[cfg(unix)]
    return unix::encode(path, serializer);
    #[cfg(not(unix))]
    Err(serde::ser::Error::custom("Value is not UTF-8"))
}

pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
    struct DirectoryVisitor;
    impl<'de> de::Visitor<'de> for DirectoryVisitor {
        type Value = PathBuf;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a string or an object with Unix bytes")
        }

        fn visit_str<E: de::Error>(self, text: &str) -> Result<PathBuf, E> {
            self.visit_string(text.to_owned())
        }

        fn visit_string<E: de::Error>(self, text: String) -> Result<PathBuf, E> {
            if text.contains('\0') {
                return Err(E::custom("Value contains NUL"));
            }
            Ok(text.into())
        }

        #[cfg(unix)]
        fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<PathBuf, A::Error> {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Raw {
                #[serde(deserialize_with = "unix::decode")]
                unix_base64: PathBuf,
            }
            Ok(Raw::deserialize(de::value::MapAccessDeserializer::new(map))?.unix_base64)
        }
    }
    deserializer.deserialize_any(DirectoryVisitor)
}

#[cfg(unix)]
mod unix {
    use super::*;
    use base64::{Engine as _, display::Base64Display, engine::general_purpose::STANDARD};
    use std::{
        ffi::OsString,
        os::unix::ffi::{OsStrExt, OsStringExt},
    };

    #[cold]
    pub(super) fn encode<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map([("unix_base64", Bytes(path.as_os_str().as_bytes()))])
    }

    struct Bytes<'a>(&'a [u8]);
    impl Serialize for Bytes<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_str(&Base64Display::new(self.0, &STANDARD))
        }
    }

    pub(super) fn decode<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
        struct BytesVisitor;
        impl de::Visitor<'_> for BytesVisitor {
            type Value = PathBuf;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("base64-encoded Unix bytes")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<PathBuf, E> {
                let bytes = STANDARD.decode(text).map_err(E::custom)?;
                if bytes.contains(&0) || std::str::from_utf8(&bytes).is_ok() {
                    return Err(E::custom("Expected non-UTF-8 bytes without NUL"));
                }
                Ok(OsString::from_vec(bytes).into())
            }
        }
        deserializer.deserialize_str(BytesVisitor)
    }
}

pub mod optional {
    use super::*;

    pub fn serialize<S: Serializer>(
        path: &Option<PathBuf>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        path.as_ref().map(Directory).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<PathBuf>, D::Error> {
        Ok(Option::<Directory>::deserialize(deserializer)?.map(|path| path.0))
    }
}

/// A program and its arguments, each encoded like a directory.
pub mod arguments {
    use super::*;
    use std::ffi::OsString;

    pub fn serialize<S: Serializer>(
        arguments: &[OsString],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(arguments.iter().map(Directory))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<OsString>, D::Error> {
        let arguments = Vec::<Directory>::deserialize(deserializer)?;
        Ok(arguments.into_iter().map(|value| value.0.into()).collect())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    #[test]
    fn directory_bytes_are_distinct_from_their_display_text() {
        let path = OsStr::from_bytes(b"/tmp/a-\xff");
        let encoded = json!({"unix_base64":"L3RtcC9hLf8="});
        assert_eq!(json!(Directory(path)), encoded);
        assert_eq!(
            serde_json::from_value::<Directory>(encoded).unwrap().0,
            Path::new(path)
        );
        let display = path.to_string_lossy();
        assert_eq!(json!(Directory(display.as_ref())), json!("/tmp/a-�"));
        assert_eq!(
            serde_json::from_value::<Directory>(json!(display))
                .unwrap()
                .0,
            Path::new(display.as_ref())
        );
    }

    #[test]
    fn invalid_directory_representations_are_rejected() {
        for value in [
            r#""/tmp/\u0000""#,
            r#"[47,255]"#,
            r#"{}"#,
            r#"{"unix_base64":null}"#,
            r#"{"unix_base64":"L/8=","extra":0}"#,
            r#"{"unix_base64":"L/8=","unix_base64":"L/4="}"#,
            r#"{"unix_base64":"L/8"}"#,
            r#"{"unix_base64":"L/9="}"#,
            r#"{"unix_base64":"L/8A"}"#,
            r#"{"unix_base64":"L3RtcA=="}"#,
        ] {
            assert!(serde_json::from_str::<Directory>(value).is_err(), "{value}");
        }
    }
}
