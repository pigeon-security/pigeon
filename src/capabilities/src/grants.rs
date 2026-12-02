//! PLACEHOLDER for Package C's branch: time-bound approval delegation's tools and storage are
//! Package A's (docs/plans/approval-delegation.md). Only the signature the console's
//! `grant-revoke` write calls is here, and it refuses; Package A's module supersedes this file
//! at merge.

use serde_json::Value;
use worker::{Env, Error, Result};

use crate::users::User;

/// `person` revokes their delegation `id`. Not built on this branch: it refuses.
pub async fn revoke(_env: &Env, _id: &str, _person: &User) -> Result<Value> {
    Err(Error::RustError("delegation not built".into()))
}
