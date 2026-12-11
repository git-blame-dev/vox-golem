//! Static presentation metadata, not runtime readiness or provider admission.
//! Regenerate consumers with `python3 scripts/generate-model-catalog.py`.
use serde::Serialize;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDescriptor {
    pub id: &'static str,
    pub label: String,
    /// Native routing labels can differ from the browser's descriptive fallback.
    pub native_label: String,
    pub agent: bool,
    pub preview: bool,
    pub supports_fast: bool,
    pub family_id: &'static str,
    pub family_label: String,
    pub short_family_label: &'static str,
    pub effort: &'static str,
    /// Explicit historical Android short labels; absent means use the full label.
    pub android_label: Option<String>,
    /// Optional descriptors do not expand InstantModelChoice/provider support.
    pub android_group: Option<&'static str>,
    pub android_compact_family_label: &'static str,
    pub android_effort_label: &'static str,
}

#[derive(Serialize)]
pub struct ModelDefaults {
    pub instant: &'static str,
    pub deep: &'static str,
    pub review: &'static str,
}

pub const DEFAULT_MODEL_CHOICES: ModelDefaults = ModelDefaults {
    instant: "local-fast",
    deep: "opencode-sol-high",
    review: "opencode-sol-high",
};

pub fn model_catalog() -> Vec<ModelDescriptor> {
    let mut models = Vec::with_capacity(48);
    for (id, name, short, preview, group) in [
        (
            "local-fast",
            "Local: Llama 3.2 3B",
            "Llama 3.2 3B",
            true,
            None,
        ),
        ("local-quality", "Local: Quality", "Quality", false, None),
        (
            "gemini-nano",
            "Local: Gemini Nano",
            "Gemini Nano",
            false,
            Some("optional"),
        ),
    ] {
        models.push(ModelDescriptor {
            id,
            label: name.into(),
            native_label: if id == "local-fast" {
                "Local: Fast"
            } else {
                name
            }
            .into(),
            agent: false,
            preview,
            supports_fast: false,
            family_id: id,
            family_label: name.into(),
            short_family_label: short,
            effort: "none",
            android_label: None,
            android_group: group,
            android_compact_family_label: short,
            android_effort_label: "No Reasoning",
        });
    }
    for (family, provider, name, compact, group, variants) in [
        (
            "custom-sol",
            "Custom",
            "GPT-6.2 Sol",
            "6.2 Sol",
            Some("custom"),
            &[
                ("custom-sol-low", "low"),
                ("custom-sol-medium", "medium"),
                ("custom-sol-high", "high"),
                ("custom-sol-xhigh", "xhigh"),
                ("custom-sol-max", "max"),
            ][..],
        ),
        (
            "custom-astra",
            "Custom",
            "GPT-6.3 Astra",
            "6.3 Astra",
            Some("custom"),
            &[
                ("custom-astra-low", "low"),
                ("custom-astra-medium", "medium"),
                ("custom-astra-high", "high"),
                ("custom-astra-xhigh", "xhigh"),
                ("custom-astra-max", "max"),
            ][..],
        ),
        (
            "custom-luna6",
            "Custom",
            "GPT-6 Luna",
            "6 Luna",
            Some("custom"),
            &[
                // Persisted historical IDs intentionally differ from the family ID.
                ("custom-luna-none", "none"),
                ("custom-luna6-low", "low"),
                ("custom-luna6-medium", "medium"),
                ("custom-luna6-high", "high"),
                ("custom-luna6-xhigh", "xhigh"),
                ("custom-luna6-max", "max"),
            ][..],
        ),
        (
            "opencode-sol",
            "OpenCode",
            "GPT-6.2 Sol",
            "6.2 Sol",
            None,
            &[
                ("opencode-sol-low", "low"),
                ("opencode-sol-medium", "medium"),
                ("opencode-sol-high", "high"),
                ("opencode-sol-xhigh", "xhigh"),
                ("opencode-sol-max", "max"),
            ][..],
        ),
        (
            "opencode-astra",
            "OpenCode",
            "GPT-6.3 Astra",
            "6.3 Astra",
            None,
            &[
                ("opencode-astra-low", "low"),
                ("opencode-astra-medium", "medium"),
                ("opencode-astra-high", "high"),
                ("opencode-astra-xhigh", "xhigh"),
                ("opencode-astra-max", "max"),
            ][..],
        ),
        (
            "opencode-luna",
            "OpenCode",
            "GPT-6 Luna",
            "6 Luna",
            None,
            &[
                ("opencode-luna-none", "none"),
                ("opencode-luna-low", "low"),
                ("opencode-luna-medium", "medium"),
                ("opencode-luna-high", "high"),
                ("opencode-luna-xhigh", "xhigh"),
                ("opencode-luna-max", "max"),
            ][..],
        ),
        (
            "agy-argon",
            "Agy",
            "Gemini 4 Argon",
            "4 Argon",
            Some("optional"),
            &[
                ("agy-argon-low", "low"),
                ("agy-argon-medium", "medium"),
                ("agy-argon-high", "high"),
            ][..],
        ),
        (
            "agy-flash",
            "Agy",
            "Gemini 3.8 Flash",
            "3.8 Flash",
            Some("optional"),
            &[
                ("agy-flash-none", "none"),
                ("agy-flash-low", "low"),
                ("agy-flash-medium", "medium"),
                ("agy-flash-high", "high"),
            ][..],
        ),
        (
            "agy-opus",
            "Agy",
            "Claude Opus 5.5",
            "Opus 5.5",
            Some("optional"),
            &[
                ("agy-opus-low", "low"),
                ("agy-opus-medium", "medium"),
                ("agy-opus-high", "high"),
            ][..],
        ),
        (
            "agy-sonnet",
            "Agy",
            "Claude Sonnet 5.5",
            "Sonnet 5.5",
            Some("optional"),
            &[
                ("agy-sonnet-low", "low"),
                ("agy-sonnet-medium", "medium"),
                ("agy-sonnet-high", "high"),
            ][..],
        ),
    ] {
        for &(id, effort) in variants {
            let suffix = match effort {
                "none" if provider != "Agy" => "No Reasoning",
                "none" => "None",
                "low" => "Low",
                "medium" => "Medium",
                "high" => "High",
                "xhigh" => "X-High",
                "max" => "Max",
                _ => unreachable!(),
            };
            let android_label = if group == Some("custom") {
                let short = match id {
                    "custom-luna-none" => "Luna",
                    _ if family == "custom-sol" => "Sol",
                    _ => name,
                };
                Some(format!(
                    "{short} {}",
                    if effort == "none" { "None" } else { suffix }
                ))
            } else {
                None
            };
            models.push(ModelDescriptor {
                id,
                label: format!("{provider}: {name} {suffix}"),
                native_label: format!(
                    "{provider}: {name} {}",
                    if effort == "none" { "None" } else { suffix }
                ),
                agent: effort != "none",
                preview: false,
                supports_fast: provider == "Custom",
                family_id: family,
                family_label: format!("{provider}: {name}"),
                short_family_label: name,
                effort,
                android_label,
                android_group: group,
                android_compact_family_label: compact,
                android_effort_label: suffix,
            });
        }
    }
    models
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_presentation_is_complete_static_metadata_without_alias_changes() {
        let models = model_catalog();
        let mut ids = std::collections::HashSet::new();
        for model in &models {
            assert!(ids.insert(model.id));
            assert!(!model.android_compact_family_label.is_empty());
            assert!(!model.android_effort_label.is_empty());
            assert!(!model.family_label.is_empty());
            if model.family_id != model.id {
                assert_eq!(
                    model.label,
                    format!("{} {}", model.family_label, model.android_effort_label)
                );
            }
        }
        for (id, compact) in [
            ("agy-argon-high", "4 Argon"),
            ("agy-flash-none", "3.8 Flash"),
            ("agy-opus-high", "Opus 5.5"),
            ("agy-sonnet-low", "Sonnet 5.5"),
        ] {
            assert_eq!(
                models
                    .iter()
                    .find(|m| m.id == id)
                    .unwrap()
                    .android_compact_family_label,
                compact
            );
        }
        for (id, historical_label) in [
            ("custom-sol-high", "Sol High"),
            ("custom-luna-none", "Luna None"),
            ("custom-luna6-low", "GPT-6 Luna Low"),
        ] {
            let model = models.iter().find(|m| m.id == id).unwrap();
            assert_eq!(model.android_label.as_deref(), Some(historical_label));
            assert_eq!(model.android_group, Some("custom"));
            assert_eq!(model.agent, model.effort != "none");
            assert!(model.supports_fast);
        }
        for id in [
            "local-fast",
            "local-quality",
            "gemini-nano",
            "agy-argon-high",
            "agy-flash-none",
            "opencode-sol-high",
            "opencode-luna-low",
        ] {
            assert!(!models.iter().find(|m| m.id == id).unwrap().supports_fast);
        }
    }

    #[test]
    fn android_presentation_preserves_version_provider_and_effort() {
        let models = model_catalog();
        for (id, compact, effort) in [
            ("custom-sol-high", "6.2 Sol", "High"),
            ("custom-luna-none", "6 Luna", "No Reasoning"),
            ("custom-luna6-low", "6 Luna", "Low"),
            ("opencode-sol-xhigh", "6.2 Sol", "X-High"),
        ] {
            let model = models.iter().find(|m| m.id == id).unwrap();
            let json = serde_json::to_value(model).unwrap();
            assert_eq!(json["androidCompactFamilyLabel"], compact);
            assert_eq!(json["androidEffortLabel"], effort);
            assert!(model.label.starts_with(if id.starts_with("custom") {
                "Custom: GPT-"
            } else {
                "OpenCode: GPT-"
            }));
            assert_eq!(
                model.short_family_label,
                model.family_label.split(": ").nth(1).unwrap()
            );
        }
    }
}
