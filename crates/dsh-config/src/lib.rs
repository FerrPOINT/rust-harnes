//! Process-level configuration shared by the native harness profiles.

mod credential_store;
mod credentials;

pub use credential_store::{CredentialRecord, CredentialStore};
pub use credentials::{
    CredentialError, CredentialSnapshot, Credentials, StoredCredentials, is_credential_reference,
    is_record_key,
};
