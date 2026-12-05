//! Popup and overlay UI builders for [`ChatWidget`].
//!
//! Covers model/reasoning selection, personality, rate-limit switch prompt,
//! collaboration-mode picker, approvals/permissions, and review popups.

pub(super) mod approvals;
pub(super) mod mcp;
pub(super) mod model_selection;
pub(super) mod rate_limit;
pub(super) mod reasoning;
mod reflex;
pub(super) mod review;
