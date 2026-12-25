//! Non-nil UUIDs for assets, entities, and documents.

use std::{error::Error, fmt, str::FromStr};

use uuid::Uuid;

/// Generates a UUID v7 from the current Unix timestamp and the platform's random-byte source.
#[cfg(any(unix, windows))]
pub fn try_uuid_v7() -> std::io::Result<Uuid> {
    use std::{
        io,
        time::{SystemTime, UNIX_EPOCH},
    };

    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis();
    if millis >= 1 << 48 {
        return Err(io::Error::other("clock is outside the UUID v7 range"));
    }
    let mut entropy = [0; 10];
    getrandom::fill(&mut entropy).map_err(io::Error::other)?;
    Ok(uuid::Builder::from_unix_timestamp_millis(millis as u64, &entropy).into_uuid())
}

macro_rules! uuid_identity {
    ($name:ident, $description:literal) => {
        uuid_identity!($name, $description, UuidIdError, UuidIdError::Invalid);
    };
    ($name:ident, $description:literal, $error:ident, $invalid:expr) => {
        #[doc = $description]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr(transparent)]
        pub struct $name(Uuid);

        impl $name {
            pub const fn try_from_uuid(uuid: Uuid) -> Result<Self, $error> {
                if uuid.is_nil() {
                    Err($error::Nil)
                } else {
                    Ok(Self(uuid))
                }
            }

            pub const fn try_from_bytes(bytes: [u8; 16]) -> Result<Self, $error> {
                Self::try_from_uuid(Uuid::from_bytes(bytes))
            }

            #[must_use]
            pub const fn as_uuid(self) -> Uuid {
                self.0
            }
        }

        impl FromStr for $name {
            type Err = $error;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::try_from_uuid(Uuid::parse_str(value).map_err($invalid)?)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, formatter)
            }
        }

        #[cfg(feature = "serde")]
        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        #[cfg(feature = "serde")]
        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = <String as serde::Deserialize>::deserialize(deserializer)?;
                text.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

pub(crate) use uuid_identity;

uuid_identity!(
    EntityUuid,
    "UUID of an entity, independent of its runtime incarnation."
);
uuid_identity!(
    DocumentId,
    "Stable UUID of a document across open and close cycles."
);

impl EntityUuid {
    /// Generates a fresh entity identity using the platform random-byte source.
    pub fn try_random() -> Result<Self, getrandom::Error> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)?;
        Ok(Self(uuid::Builder::from_random_bytes(bytes).into_uuid()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UuidIdError {
    Invalid(uuid::Error),
    Nil,
}

impl fmt::Display for UuidIdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(error) => error.fmt(formatter),
            Self::Nil => formatter.write_str("identity UUID must not be nil"),
        }
    }
}

impl Error for UuidIdError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Invalid(error) => Some(error),
            Self::Nil => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AssetId;

    #[test]
    fn conversion_retains_existing_uuid_values_and_rejects_nil() {
        let text = "2f0d71c7-14fc-4ed4-b48b-1c61bba8b97f";
        let uuid = Uuid::parse_str(text).unwrap();
        assert_eq!(text.parse::<AssetId>().unwrap().as_uuid(), uuid);
        assert_eq!(
            AssetId::try_from_bytes(*uuid.as_bytes()).unwrap().as_uuid(),
            uuid
        );
        assert_eq!(AssetId::try_from_bytes([0; 16]), Err(UuidIdError::Nil));
        assert_eq!(EntityUuid::try_from_uuid(uuid).unwrap().to_string(), text);
        assert_eq!(DocumentId::try_from_uuid(uuid).unwrap().as_uuid(), uuid);
        assert_eq!(AssetId::try_from_uuid(Uuid::nil()), Err(UuidIdError::Nil));
        assert_eq!(
            EntityUuid::try_from_uuid(Uuid::nil()),
            Err(UuidIdError::Nil)
        );
        assert_eq!(
            DocumentId::try_from_uuid(Uuid::nil()),
            Err(UuidIdError::Nil)
        );
    }
}
