//! Model catalog + effort mapping for Google Antigravity CLI (`agy`).
//!
//! Exposes the real models supported by the Antigravity CLI / Gemini runtime,
//! with reasoning ladders and context options.

use komet_proto::{
    Model, ModelOption, ModelOptionChoice, REASONING_MODEL_VARIANTS, ReasoningLevel,
};

pub fn default_model() -> &'static str {
    "gemini-3.8-flash-high"
}

/// The 1M/2M context-window selector available on Gemini frontier models.
pub(crate) fn context_window() -> ModelOption {
    ModelOption {
        id: "contextWindow".into(),
        label: "Context Window".into(),
        choices: vec![
            ModelOptionChoice {
                id: "1m".into(),
                label: "1M".into(),
            },
            ModelOptionChoice {
                id: "2m".into(),
                label: "2M".into(),
            },
        ],
        default_choice: "1m".into(),
    }
}

pub(crate) const STANDARD_LADDER: &[ReasoningLevel] = &[
    ReasoningLevel::Low,
    ReasoningLevel::Medium,
    ReasoningLevel::High,
];

pub(crate) const MINIMAL_LADDER: &[ReasoningLevel] = &[ReasoningLevel::Low];

const HIGH_ONLY: &[ReasoningLevel] = &[ReasoningLevel::High];
const MEDIUM_ONLY: &[ReasoningLevel] = &[ReasoningLevel::Medium];
const LOW_ONLY: &[ReasoningLevel] = &[ReasoningLevel::Low];
const XHIGH_ONLY: &[ReasoningLevel] = &[ReasoningLevel::XHigh];

const BAKED_SUFFIXES: &[(&str, ReasoningLevel)] = &[
    ("-low", ReasoningLevel::Low),
    ("-medium", ReasoningLevel::Medium),
    ("-high", ReasoningLevel::High),
    ("-xhigh", ReasoningLevel::XHigh),
];

fn model(id: &str, label: &str, description: &str, options: Vec<ModelOption>) -> Model {
    Model {
        id: id.into(),
        label: label.into(),
        description: (!description.is_empty()).then(|| description.into()),
        reasoning_levels: ladder_for(id).to_vec(),
        options,
    }
}

/// Effort already encoded in the model id (`gemini-3.8-flash-high`, …).
/// `agy` rejects a *different* `--effort` as a
/// conflict (`--model gemini-3.8-flash-high conflicts with --effort=medium`).
fn retired_model(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    id.contains("claude") || id.contains("gpt")
}

fn baked_effort(model: &str) -> Option<ReasoningLevel> {
    BAKED_SUFFIXES
        .iter()
        .find_map(|(suffix, level)| model.ends_with(suffix).then_some(*level))
}

/// Reasoning ladder advertised for a model. Suffixed Gemini ids expose the
/// single baked tier (switching effort means picking a different model).
pub(crate) fn ladder_for(id: &str) -> &'static [ReasoningLevel] {
    if retired_model(id) {
        return &[];
    }
    match baked_effort(id) {
        Some(ReasoningLevel::High) => HIGH_ONLY,
        Some(ReasoningLevel::Medium) => MEDIUM_ONLY,
        Some(ReasoningLevel::Low) => LOW_ONLY,
        Some(ReasoningLevel::XHigh) => XHIGH_ONLY,
        _ if id.contains("lite") => MINIMAL_LADDER,
        _ => STANDARD_LADDER,
    }
}

/// Map the reasoning level to the `--effort` flag value accepted by `agy`.
///
/// `agy` only accepts `low`/`medium`/`high`, and only for models that neither
/// bake effort into the id nor belong to a retired provider family.
pub fn to_effort(level: Option<ReasoningLevel>, model: Option<&str>) -> Option<&'static str> {
    let model = match model {
        Some(m) if !m.is_empty() => m,
        _ => default_model(),
    };
    if retired_model(model) || baked_effort(model).is_some() || model_has_variants(model) {
        return None;
    }
    match level? {
        ReasoningLevel::Minimal | ReasoningLevel::Low => Some("low"),
        ReasoningLevel::Medium => Some("medium"),
        ReasoningLevel::High
        | ReasoningLevel::XHigh
        | ReasoningLevel::Max
        | ReasoningLevel::Ultra
        | ReasoningLevel::Ultracode
        | ReasoningLevel::Ultrathink => Some("high"),
    }
}

fn model_has_variants(id: &str) -> bool {
    static_models().iter().any(|model| {
        model.id == id
            && model
                .options
                .iter()
                .any(|option| option.id == REASONING_MODEL_VARIANTS)
    })
}

/// Resolve a run's `(catalog id, reasoning)` pair to the id `agy` accepts on
/// `--model`. Collapsed families bake effort into suffixed variant ids
/// (`gemini-3.1-pro` + High → `gemini-3.1-pro-high`): the picker and chat
/// config keep the FAMILY id so engine catalog validation sees a listed id,
/// and this boundary performs the wire translation. Ids that are already
/// wire ids (saved before the collapse, or live-discovered unsuffixed models)
/// pass through unchanged. A missing/unmatched level falls back to the
/// variant option's default choice.
pub fn wire_model_id<'a>(
    models: &'a [Model],
    model: &'a str,
    reasoning: Option<ReasoningLevel>,
) -> &'a str {
    let Some(entry) = models.iter().find(|m| m.id == model) else {
        return model;
    };
    let Some(option) = entry
        .options
        .iter()
        .find(|o| o.id == REASONING_MODEL_VARIANTS)
    else {
        return model;
    };
    let wanted = reasoning.map(|level| level.as_thinking_id());
    option
        .choices
        .iter()
        .find(|choice| Some(choice.id.as_str()) == wanted)
        .or_else(|| {
            option
                .choices
                .iter()
                .find(|choice| choice.id == option.default_choice)
        })
        .map_or(model, |choice| choice.label.as_str())
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c2 in chars.by_ref() {
                    if c2.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parse the text output of `agy models` into a list of models.
pub fn parse_models(output: &str) -> Vec<Model> {
    let mut models = Vec::new();
    let static_list = static_models();
    // agy models prints an animated terminal spinner separated by '\r'.
    // Normalizing '\r' into '\n' separates spinner frames from actual model lines.
    let normalized = output.replace('\r', "\n");
    let cleaned = strip_ansi(&normalized);

    for line in cleaned.lines() {
        let trimmed = line.trim();
        // Skip progress indicators (like "Fetching available models..."), headers, or empty lines
        if trimmed.is_empty()
            || trimmed.contains("Fetching available models")
            || trimmed.starts_with("Usage")
            || trimmed.starts_with("Flags:")
            || trimmed.starts_with("List available")
            || trimmed.starts_with('-')
        {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.is_empty() {
            continue;
        }
        let id = parts[0];
        // Ensure id looks like a valid model identifier
        if !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
            || retired_model(id)
        {
            continue;
        }
        let label = if parts.len() > 1 {
            parts[1..].join(" ")
        } else {
            static_list
                .iter()
                .find(|m| m.id == id)
                .map(|m| m.label.clone())
                .unwrap_or_else(|| id.to_string())
        };
        let options = if id.contains("gemini") {
            vec![context_window()]
        } else {
            Vec::new()
        };
        let description = static_list
            .iter()
            .find(|m| m.id == id)
            .and_then(|m| m.description.as_deref())
            .unwrap_or("");
        models.push(model(id, &label, description, options));
    }
    // No static fallback: an empty parse means the probe found nothing, and
    // the caller surfaces that as a Protocol error. `static_list` above only
    // enriches labels/descriptions of LIVE-discovered ids.
    collapse_variants(models)
}

fn level_id(level: ReasoningLevel) -> &'static str {
    match level {
        ReasoningLevel::Low => "low",
        ReasoningLevel::Medium => "medium",
        ReasoningLevel::High => "high",
        ReasoningLevel::XHigh => "xhigh",
        _ => unreachable!("baked suffixes only represent low through xhigh"),
    }
}

fn collapse_variants(models: Vec<Model>) -> Vec<Model> {
    let mut output: Vec<Model> = Vec::new();
    for model in models {
        let Some((suffix, level)) = BAKED_SUFFIXES
            .iter()
            .find(|(suffix, _)| model.id.ends_with(*suffix))
        else {
            output.push(model);
            continue;
        };
        let family = model.id.trim_end_matches(*suffix);
        let ix = output.iter().position(|row| row.id == family);
        if ix.is_none() {
            let label = model
                .label
                .rsplit_once(" (")
                .filter(|(_, tier)| tier.ends_with(')'))
                .map_or_else(|| model.label.clone(), |(base, _)| base.to_string());
            output.push(Model {
                id: family.into(),
                label,
                description: model.description.clone(),
                reasoning_levels: Vec::new(),
                options: model.options.clone(),
            });
        }
        let row_ix = ix.unwrap_or_else(|| output.len() - 1);
        let row = &mut output[row_ix];
        row.reasoning_levels.push(*level);
        let variant = ModelOptionChoice {
            id: level_id(*level).into(),
            label: model.id,
        };
        if let Some(option) = row
            .options
            .iter_mut()
            .find(|o| o.id == REASONING_MODEL_VARIANTS)
        {
            option.choices.push(variant);
            if *level == ReasoningLevel::High {
                option.default_choice = "high".into();
            }
        } else {
            row.options.push(ModelOption {
                id: REASONING_MODEL_VARIANTS.into(),
                label: String::new(),
                choices: vec![variant],
                default_choice: level_id(*level).into(),
            });
        }
    }
    for row in &mut output {
        row.reasoning_levels.sort_by_key(|level| {
            BAKED_SUFFIXES
                .iter()
                .position(|(_, candidate)| candidate == level)
                .unwrap_or(usize::MAX)
        });
        if let Some(option) = row
            .options
            .iter_mut()
            .find(|option| option.id == REASONING_MODEL_VARIANTS)
        {
            option.choices.sort_by_key(|choice| {
                BAKED_SUFFIXES
                    .iter()
                    .position(|(_, level)| level_id(*level) == choice.id)
                    .unwrap_or(usize::MAX)
            });
        }
    }
    output
}

/// Curated official Antigravity CLI models (matching live `agy models` output —
/// keep in sync; stale ids are rejected by agy with "Requested model is not
/// valid").
pub fn static_models() -> Vec<Model> {
    collapse_variants(vec![
        model(
            "gemini-3.8-flash-high",
            "Gemini 3.8 Flash (High)",
            "Fast frontier model with high reasoning & coding",
            vec![context_window()],
        ),
        model(
            "gemini-3.8-flash-medium",
            "Gemini 3.8 Flash (Medium)",
            "Fast frontier model with medium reasoning & coding",
            vec![context_window()],
        ),
        model(
            "gemini-3.8-flash-low",
            "Gemini 3.8 Flash (Low)",
            "Fast frontier model with low reasoning & coding",
            vec![context_window()],
        ),
        model(
            "gemini-3.8-flash-xhigh",
            "Gemini 3.8 Flash (X-High)",
            "Fast frontier model with extra high reasoning & coding",
            vec![context_window()],
        ),
        model(
            "gemini-3.7-flash-high",
            "Gemini 3.7 Flash (High)",
            "Frontier model with high reasoning effort",
            vec![context_window()],
        ),
        model(
            "gemini-3.7-flash-medium",
            "Gemini 3.7 Flash (Medium)",
            "Frontier model with medium reasoning effort",
            vec![context_window()],
        ),
        model(
            "gemini-3.7-flash-low",
            "Gemini 3.7 Flash (Low)",
            "Frontier model with low reasoning effort",
            vec![context_window()],
        ),
        model(
            "gemini-3.6-flash-high",
            "Gemini 3.6 Flash (High)",
            "Lightweight fast model with high reasoning",
            vec![context_window()],
        ),
        model(
            "gemini-3.6-flash-medium",
            "Gemini 3.6 Flash (Medium)",
            "Lightweight fast model with medium reasoning",
            vec![context_window()],
        ),
        model(
            "gemini-3.6-flash-low",
            "Gemini 3.6 Flash (Low)",
            "Lightweight fast model with low reasoning",
            vec![context_window()],
        ),
        model(
            "gemini-3.1-pro-high",
            "Gemini 3.1 Pro (High)",
            "Advanced reasoning and deep code analysis",
            vec![context_window()],
        ),
        model(
            "gemini-3.1-pro-low",
            "Gemini 3.1 Pro (Low)",
            "Advanced reasoning and deep code analysis (fast)",
            vec![context_window()],
        ),
        model(
            "gemini-helium-low",
            "Gemini Helium (Low)",
            "Gemini Helium reasoning model",
            vec![context_window()],
        ),
        model(
            "gemini-helium-medium",
            "Gemini Helium (Medium)",
            "Gemini Helium reasoning model",
            vec![context_window()],
        ),
        model(
            "gemini-helium-high",
            "Gemini Helium (High)",
            "Gemini Helium reasoning model",
            vec![context_window()],
        ),
        model(
            "gemini-helium-xhigh",
            "Gemini Helium (X-High)",
            "Gemini Helium reasoning model",
            vec![context_window()],
        ),
        model(
            "gemini-4-hydrogen-low",
            "Gemini 4 Hydrogen (Low)",
            "Gemini 4 Hydrogen reasoning model",
            vec![context_window()],
        ),
        model(
            "gemini-4-hydrogen-medium",
            "Gemini 4 Hydrogen (Medium)",
            "Gemini 4 Hydrogen reasoning model",
            vec![context_window()],
        ),
        model(
            "gemini-4-hydrogen-high",
            "Gemini 4 Hydrogen (High)",
            "Gemini 4 Hydrogen reasoning model",
            vec![context_window()],
        ),
        model(
            "gemini-4-hydrogen-xhigh",
            "Gemini 4 Hydrogen (X-High)",
            "Gemini 4 Hydrogen reasoning model",
            vec![context_window()],
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_mapping_works() {
        // Unsuffixed models (none in the current catalog; default is baked).
        assert_eq!(to_effort(None, Some("gemini-future")), None);
        assert_eq!(
            to_effort(Some(ReasoningLevel::Low), Some("gemini-future")),
            Some("low")
        );
        assert_eq!(
            to_effort(Some(ReasoningLevel::Medium), Some("gemini-future")),
            Some("medium")
        );
        assert_eq!(
            to_effort(Some(ReasoningLevel::High), Some("gemini-future")),
            Some("high")
        );
        assert_eq!(
            to_effort(Some(ReasoningLevel::Max), Some("gemini-future")),
            Some("high")
        );
        assert_eq!(
            to_effort(Some(ReasoningLevel::Ultra), Some("gemini-future")),
            Some("high")
        );
        // Retired model families never receive an --effort flag.
        assert_eq!(
            to_effort(Some(ReasoningLevel::High), Some("claude-sonnet-4-6")),
            None
        );
        assert_eq!(
            to_effort(
                Some(ReasoningLevel::Medium),
                Some("claude-opus-4-6-thinking")
            ),
            None
        );
        // Suffixed ids already select effort; a leftover picker value must not
        // be forwarded (agy treats a mismatch as a conflict).
        assert_eq!(
            to_effort(Some(ReasoningLevel::Medium), Some("gemini-3.8-flash-high")),
            None
        );
        assert_eq!(
            to_effort(Some(ReasoningLevel::High), Some("gemini-3.8-flash-high")),
            None
        );
        assert_eq!(
            to_effort(Some(ReasoningLevel::High), Some("gpt-oss-120b-medium")),
            None
        );
        // Default model is gemini-3.8-flash-high — omit --effort when unspecified.
        assert_eq!(to_effort(Some(ReasoningLevel::Medium), None), None);
    }

    #[test]
    fn parse_models_empty_output_yields_no_models() {
        // Live-only: an empty/blank `agy models` parse must come back empty
        // (the caller maps it to a Protocol error) — never the static list.
        assert!(parse_models("").is_empty());
        assert!(parse_models("   \n  \n").is_empty());
        assert!(parse_models("Fetching available models...\n").is_empty());
    }

    #[test]
    fn antigravity_models_exclude_retired_claude_and_gpt_entries() {
        let parsed = parse_models(
            "claude-sonnet-4-6 Claude Sonnet\nclaude-opus-4-6-thinking Claude Opus\ngpt-oss-120b-medium GPT OSS\ngemini-3.8-flash-high Gemini Flash\n",
        );
        assert_eq!(
            parsed
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            vec!["gemini-3.8-flash"]
        );

        let static_ids: Vec<String> = static_models().into_iter().map(|model| model.id).collect();
        assert!(!static_ids.iter().any(|id| id.contains("claude")));
        assert!(!static_ids.iter().any(|id| id.contains("gpt")));
        assert!(ladder_for("claude-sonnet-4-6").is_empty());
        assert!(ladder_for("gpt-oss-120b-medium").is_empty());
    }

    #[test]
    fn static_models_contain_defaults_and_flash() {
        let models = static_models();
        assert!(models.iter().any(|m| m.id == "gemini-3.8-flash"));
        assert!(models.iter().any(|m| m.id == "gemini-3.7-flash"));
        assert!(models.iter().any(|m| m.id == "gemini-3.1-pro"));
        assert!(!models.iter().any(|m| retired_model(&m.id)));
        assert!(models.iter().any(|m| m.id == "gemini-3.8-flash"));
        for family in ["gemini-helium", "gemini-4-hydrogen"] {
            let model = models.iter().find(|model| model.id == family).unwrap();
            assert_eq!(
                model.reasoning_levels,
                [
                    ReasoningLevel::Low,
                    ReasoningLevel::Medium,
                    ReasoningLevel::High,
                    ReasoningLevel::XHigh,
                ]
            );
            for level in model.reasoning_levels.iter().copied() {
                assert!(
                    model
                        .id_for_reasoning(Some(level))
                        .ends_with(level_id(level))
                );
            }
        }
    }

    #[test]
    fn parse_models_handles_carriage_returns_and_spinners() {
        let sample = "⠋ Fetching available models...\r⠙ Fetching available models...\r\x1b[32mgemini-3.8-flash-high     Gemini 3.8 Flash (High)\x1b[0m\ngemini-3.8-flash-medium   Gemini 3.8 Flash (Medium)\n";
        let parsed = parse_models(sample);
        assert!(
            parsed
                .iter()
                .any(|m| m.id == "gemini-3.8-flash" && m.label == "Gemini 3.8 Flash")
        );
        assert_eq!(
            parsed.iter().filter(|m| m.id == "gemini-3.8-flash").count(),
            1
        );
        let flash_high = parsed.iter().find(|m| m.id == "gemini-3.8-flash").unwrap();
        assert_eq!(
            flash_high.reasoning_levels,
            vec![ReasoningLevel::Medium, ReasoningLevel::High]
        );
    }

    #[test]
    fn static_gemini_models_have_baked_effort_ladders() {
        let models = static_models();
        let pro_high = models.iter().find(|m| m.id == "gemini-3.1-pro").unwrap();
        assert_eq!(
            pro_high.reasoning_levels,
            vec![ReasoningLevel::Low, ReasoningLevel::High]
        );
        assert_eq!(ladder_for("gemini-helium-xhigh"), XHIGH_ONLY);
    }
}
