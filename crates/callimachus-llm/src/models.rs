//! Pinned current-generation Claude model IDs, plus helpers for model families,
//! generations, and `"latest"` resolution against the Anthropic Models API.
//!
//! The defaults (`TierConfig::default`, the Anthropic provider) are
//! [`LATEST`], resolved against the Models API when the Anthropic provider is
//! built for a run. The pinned ids below are the documented values for anyone
//! who wants to pin a model instead.

use serde::Deserialize;

use crate::{
    error::{LlmError, Result},
    provider::LlmProvider,
};

/// Pinned current Haiku (use to opt out of `"latest"`). No date suffix.
pub const HAIKU: &str = "claude-haiku-5-5";
/// Pinned current Sonnet. No date suffix.
pub const SONNET: &str = "claude-sonnet-5-5";
/// Pinned current Opus. No date suffix.
pub const OPUS: &str = "claude-opus-5-5";

/// The literal accepted as a tier model value to opt in to newest-model resolution.
pub const LATEST: &str = "latest";

/// First model generation that rejects non-default sampling params
/// (`temperature`) and runs adaptive thinking by default.
const FIRST_RESTRICTED_GENERATION: u32 = 5;

/// Extra output tokens added on top of the requested `max_tokens` for
/// generation-5+ models whose thinking can't be turned off, so thinking can't
/// starve the answer. Unused budget isn't billed.
pub const THINKING_HEADROOM: u32 = 8000;

/// How the Anthropic provider treats thinking on generation-5+ models
/// (`[llm] thinking`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThinkingMode {
    /// Send nothing extra: the API's adaptive thinking, and the request's
    /// `max_tokens` as-is (starvable by small budgets).
    Auto,
    /// Turn thinking off where the API allows it; otherwise add
    /// [`THINKING_HEADROOM`]. The default.
    #[default]
    OffWhenPossible,
    /// Keep adaptive thinking and add [`THINKING_HEADROOM`].
    On,
}

impl ThinkingMode {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "auto" => Ok(Self::Auto),
            "off-when-possible" => Ok(Self::OffWhenPossible),
            "on" => Ok(Self::On),
            other => Err(LlmError::Other(format!(
                "unknown thinking mode '{other}'; use: auto, off-when-possible, on"
            ))),
        }
    }
}

/// What to send so a request's `max_tokens` stays the budget for the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThinkingPlan {
    /// The `thinking.type` to send (the only field), or `None` to send no
    /// `thinking` param.
    pub thinking_type: Option<&'static str>,
    /// Tokens added to the requested `max_tokens`.
    pub headroom: u32,
}

/// Family policy table for generation-5+ models (older models are untouched).
///
/// * Haiku: `thinking: disabled` (400-free at effort `high` or below).
/// * Sonnet: `disabled` 400s; `between_tools` means no thinking without tools
///   (effort `high` or below, no sibling fields).
/// * Opus and any other gen-5+ model: thinking can't be disabled, so headroom.
///
/// Effort above `high` can't carry either switch, so it falls back to headroom.
pub fn thinking_plan(model: &str, mode: ThinkingMode, effort: Option<&str>) -> ThinkingPlan {
    const NONE: ThinkingPlan = ThinkingPlan {
        thinking_type: None,
        headroom: 0,
    };
    const HEADROOM: ThinkingPlan = ThinkingPlan {
        thinking_type: None,
        headroom: THINKING_HEADROOM,
    };
    if !is_restricted_generation(model) {
        return NONE;
    }
    match mode {
        ThinkingMode::Auto => NONE,
        ThinkingMode::On => HEADROOM,
        ThinkingMode::OffWhenPossible => {
            let switchable = matches!(effort, Some("low" | "medium" | "high"));
            match Family::of(model) {
                Some(Family::Haiku) if switchable => ThinkingPlan {
                    thinking_type: Some("disabled"),
                    headroom: 0,
                },
                Some(Family::Sonnet) if switchable => ThinkingPlan {
                    thinking_type: Some("between_tools"),
                    headroom: 0,
                },
                _ => HEADROOM,
            }
        }
    }
}

/// A model family that `"latest"` can resolve within.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Haiku,
    Sonnet,
    Opus,
}

impl Family {
    pub fn as_str(self) -> &'static str {
        match self {
            Family::Haiku => "haiku",
            Family::Sonnet => "sonnet",
            Family::Opus => "opus",
        }
    }

    /// Family of a Claude model ID (`claude-opus-5-5` → Opus), if any.
    pub fn of(model: &str) -> Option<Family> {
        [Family::Haiku, Family::Sonnet, Family::Opus]
            .into_iter()
            .find(|f| model.contains(f.as_str()))
    }

    fn id_prefix(self) -> String {
        format!("claude-{}-", self.as_str())
    }
}

/// One entry from `GET /v1/models`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: String,
    /// RFC 3339 timestamp. Lexicographic order matches chronological order
    /// for same-format UTC timestamps; we parse to be safe.
    pub created_at: String,
}

/// Generation of a Claude model ID: `claude-sonnet-5-5` → 5,
/// `claude-3-5-haiku-…` → 3. `None` for non-Claude names.
pub fn generation(model: &str) -> Option<u32> {
    let rest = model.strip_prefix("claude-")?;
    rest.split('-')
        .find_map(|seg| seg.parse::<u32>().ok())
        .filter(|n| *n < 100) // skip date suffixes like 20250929
}

/// Whether the model rejects non-default sampling params and runs adaptive
/// thinking (Claude generation 5 and later).
pub fn is_restricted_generation(model: &str) -> bool {
    generation(model).is_some_and(|g| g >= FIRST_RESTRICTED_GENERATION)
}

fn created_key(m: &ModelInfo) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(&m.created_at)
        .map(|d| d.with_timezone(&chrono::Utc))
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MIN_UTC)
}

/// Newest model (by `created_at`) whose id starts with `claude-{family}-`.
pub fn newest_in_family(models: &[ModelInfo], family: Family) -> Option<&ModelInfo> {
    let prefix = family.id_prefix();
    models
        .iter()
        .filter(|m| m.id.starts_with(&prefix))
        .max_by_key(|m| created_key(m))
}

/// A model in `family` created after the pinned `configured` model, if any.
///
/// The configured model must itself be listed to be dated; an unlisted id
/// (e.g. a custom alias) yields `None` rather than a guess.
pub fn newer_than<'a>(
    configured: &str,
    family: Family,
    models: &'a [ModelInfo],
) -> Option<&'a ModelInfo> {
    let configured_created = created_key(models.iter().find(|m| m.id == configured)?);
    newest_in_family(models, family).filter(|n| created_key(n) > configured_created)
}

/// Resolve one configured tier model against the fetched model list.
///
/// * `"latest"` → newest model in `family`; error if none.
/// * pinned → returned unchanged, with a single `warn!` if a newer model in
///   the same family exists.
pub fn resolve_one(configured: &str, family: Family, models: &[ModelInfo]) -> Result<String> {
    if configured == LATEST {
        return newest_in_family(models, family)
            .map(|m| m.id.clone())
            .ok_or_else(|| {
                LlmError::Other(format!(
                    "cannot resolve \"latest\" for {f} tier: Models API returned no claude-{f}-* model",
                    f = family.as_str()
                ))
            });
    }
    if let Some(n) = newer_than(configured, family, models) {
        tracing::warn!(
            "newer {} model available: {} (configured: {})",
            family.as_str(),
            n.id,
            configured
        );
    }
    Ok(configured.to_string())
}

/// Resolve `[haiku, sonnet, opus]` tier model values once, using one Models API
/// listing. Returns `Ok(None)` when the provider has no Models API
/// (dry-run, Claude Code CLI): the configured values are used as-is.
///
/// Fails fast if any `"latest"` cannot be resolved. A failed listing is an
/// error only when some tier asked for `"latest"`; for fully pinned configs
/// the staleness check is best-effort and never fails the run.
pub async fn resolve_tier_models(
    provider: &dyn LlmProvider,
    configured: [&str; 3],
) -> Result<Option<[String; 3]>> {
    let wants_latest = configured.contains(&LATEST);
    let Some(listed) = provider.list_models().await else {
        return Ok(None);
    };
    let models = match listed {
        Ok(m) => m,
        Err(e) if wants_latest => {
            return Err(LlmError::Other(format!(
                "cannot resolve \"latest\" model: Models API request failed: {e}"
            )));
        }
        Err(e) => {
            tracing::debug!("model staleness check skipped: {e}");
            return Ok(Some(configured.map(str::to_string)));
        }
    };
    let families = [Family::Haiku, Family::Sonnet, Family::Opus];
    let mut out = [String::new(), String::new(), String::new()];
    for i in 0..3 {
        out[i] = resolve_one(configured[i], families[i], &models)?;
        if configured[i] == LATEST {
            tracing::warn!(
                "[pipeline] resolved latest:{} → {}",
                families[i].as_str(),
                out[i]
            );
        }
    }
    Ok(Some(out))
}

/// Resolve the single model used when tier routing is disabled (`[llm].model`,
/// or the provider default, which is `"latest"`).
///
/// * `"latest"` → newest Haiku (the provider default family) via the Models
///   API; `Ok(Some(id))`. A failed listing or no match is an error.
/// * pinned → best-effort staleness `warn!`, never fails on API errors;
///   `Ok(None)`.
///
/// Providers without a Models API (dry-run, Claude Code CLI) yield `Ok(None)`.
pub async fn resolve_single_model(
    provider: &dyn LlmProvider,
    configured: &str,
) -> Result<Option<String>> {
    let family = if configured == LATEST {
        Family::Haiku
    } else {
        match Family::of(configured) {
            Some(f) => f,
            None => return Ok(None),
        }
    };
    let Some(listed) = provider.list_models().await else {
        return Ok(None);
    };
    match listed {
        Ok(models) => {
            let id = resolve_one(configured, family, &models)?;
            if configured == LATEST {
                tracing::warn!("[pipeline] resolved latest:haiku (base model) → {id}");
                return Ok(Some(id));
            }
        }
        Err(e) if configured == LATEST => {
            return Err(LlmError::Other(format!(
                "cannot resolve \"latest\" model: Models API request failed: {e}"
            )));
        }
        Err(e) => tracing::debug!("model staleness check skipped: {e}"),
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(id: &str, created: &str) -> ModelInfo {
        ModelInfo {
            id: id.into(),
            created_at: created.into(),
        }
    }

    #[test]
    fn pinned_ids_have_no_date_suffix() {
        assert_eq!(HAIKU, "claude-haiku-5-5");
        assert_eq!(SONNET, "claude-sonnet-5-5");
        assert_eq!(OPUS, "claude-opus-5-5");
    }

    #[test]
    fn generation_parsing() {
        assert_eq!(generation("claude-sonnet-5-5"), Some(5));
        assert_eq!(generation("claude-haiku-4-5-20251001"), Some(4));
        assert_eq!(generation("claude-3-5-haiku-20241022"), Some(3));
        assert_eq!(generation("claude-opus-4-20250514"), Some(4));
        assert_eq!(generation("gpt-4"), None);
        assert_eq!(generation("dry-run"), None);
        assert!(is_restricted_generation("claude-opus-5-5"));
        assert!(is_restricted_generation("claude-sonnet-6-0"));
        assert!(!is_restricted_generation("claude-sonnet-4-6"));
    }

    #[test]
    fn newest_filters_family_and_picks_latest_created() {
        let models = vec![
            m("claude-sonnet-4-5", "2025-09-29T00:00:00Z"),
            m("claude-sonnet-5-5", "2026-06-01T00:00:00Z"),
            m("claude-haiku-5-5", "2026-07-01T00:00:00Z"),
        ];
        assert_eq!(
            newest_in_family(&models, Family::Sonnet).unwrap().id,
            "claude-sonnet-5-5"
        );
        assert!(newest_in_family(&models, Family::Opus).is_none());
    }

    #[test]
    fn latest_without_match_errors() {
        let models = vec![m("claude-haiku-5-5", "2026-07-01T00:00:00Z")];
        assert!(resolve_one(LATEST, Family::Opus, &models).is_err());
    }

    #[test]
    fn newer_than_detects_only_newer_models() {
        let models = vec![
            m("claude-sonnet-5-5", "2026-06-01T00:00:00Z"),
            m("claude-sonnet-5-6", "2026-09-01T00:00:00Z"),
        ];
        assert_eq!(
            newer_than("claude-sonnet-5-5", Family::Sonnet, &models)
                .unwrap()
                .id,
            "claude-sonnet-5-6"
        );
        assert!(newer_than("claude-sonnet-5-6", Family::Sonnet, &models).is_none());
        assert!(newer_than("claude-sonnet-5-5", Family::Opus, &models).is_none());
    }

    #[test]
    fn pinned_is_returned_unchanged() {
        let models = vec![
            m("claude-sonnet-5-5", "2026-06-01T00:00:00Z"),
            m("claude-sonnet-5-6", "2026-09-01T00:00:00Z"),
        ];
        assert_eq!(
            resolve_one("claude-sonnet-5-5", Family::Sonnet, &models).unwrap(),
            "claude-sonnet-5-5"
        );
    }
}
