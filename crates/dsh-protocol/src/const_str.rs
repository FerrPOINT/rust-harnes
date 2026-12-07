//! Shared macro for contract constant-string marker types.
//!
//! A `const_string!` type has exactly one wire value; serde accepts only that
//! string and always serializes it back. Used for JSON Schema `const` string
//! positions (role tags, closed `kind` discriminators, marker enums).

/// Defines a single-valued string enum modelling a JSON Schema `const`.
macro_rules! const_string {
    ($(#[$meta:meta])* $name:ident = $value:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        pub enum $name {
            /// The only admitted value.
            #[serde(rename = $value)]
            Expected,
        }

        impl $name {
            /// The wire value of the constant.
            pub const VALUE: &'static str = $value;
        }

        impl Default for $name {
            fn default() -> Self {
                Self::Expected
            }
        }
    };
}

pub(crate) use const_string;
