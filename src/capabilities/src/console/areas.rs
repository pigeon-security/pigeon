//! The settings sheet's capability areas (docs/plans/console-timeline.md, T10–T15): the
//! console's own reads that plan an area's Enable or Disable as one record change
//! (`app_area_plan`), plan several email forwarding changes under one passkey
//! (`app_email_forward_plan`), and answer the space's site footer (`app_site_footer`). Phase 0:
//! on `/app/op`'s READS, not built.

use serde_json::Value;
use worker::{Error, Result};

use crate::Context;

/// Plans turning one area on or off.
pub const AREA_PLAN: &str = "app_area_plan";
/// Plans email forwarding changes.
pub const EMAIL_FORWARD_PLAN: &str = "app_email_forward_plan";
/// The space's site footer.
pub const SITE_FOOTER: &str = "app_site_footer";

fn not_built(name: &str) -> Error {
    Error::RustError(format!("{name} is not built yet"))
}

/// `app_area_plan {instance, area, on}`: `{instance, version, record, digest, diff}`.
pub async fn area_plan(_cx: &Context<'_>, _args: &Value) -> Result<Value> {
    Err(not_built(AREA_PLAN))
}

/// `app_email_forward_plan {instance, changes}`: the same shape as [`area_plan`].
pub async fn email_forward_plan(_cx: &Context<'_>, _args: &Value) -> Result<Value> {
    Err(not_built(EMAIL_FORWARD_PLAN))
}

/// `app_site_footer {instance}`: `{text, alternate, link}`, or null.
pub async fn site_footer(_cx: &Context<'_>, _args: &Value) -> Result<Value> {
    Err(not_built(SITE_FOOTER))
}
