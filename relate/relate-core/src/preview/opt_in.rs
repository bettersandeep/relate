//! Preview opt-in parsing, warning carriers, and multi-source resolution (ADR-0719, ADR-0931).

use std::collections::HashSet;

use crate::Error;

use super::{preview_feature_disabled, PreviewFeature, PREVIEW_FEATURES};

/// The preview opt-in's environment variable (ADR-0371).
pub const PREVIEW_ENV_VAR: &str = "RELATE_PREVIEW";

/// The store-committed config file's one spelling (ADR-0719 decision 1).
pub const STORE_CONFIG_FILE: &str = "relate.yaml";

/// The committed ontology file's YAML spelling at a directory store's root (ADR-0649).
pub const ONTOLOGY_YAML_FILE: &str = "ontology.yaml";

/// The committed ontology file's JSON spelling at a directory store's root (ADR-0649).
pub const ONTOLOGY_JSON_FILE: &str = "ontology.json";

closed_vocabulary!(
    PreviewSource,
    "One of the preview opt-in's three additive carriers (ADR-0719 decision 3): \
     `Env` (`RELATE_PREVIEW`), `Config` (`relate.yaml`), and `Option` (`OpenOptions.preview`).",
    [Env, Config, Option]
);

fn known_feature_names() -> String {
    PreviewFeature::iter_listed()
        .map(|feature| feature.kebab_name())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Typed warning recorded when an opt-in source names an unrecognized preview feature (ADR-0931).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewWarning {
    source: PreviewSource,
    label: String,
    name: String,
}

impl PreviewWarning {
    /// The opt-in carrier that supplied the unrecognized name.
    pub fn source(&self) -> PreviewSource {
        self.source
    }

    /// Source label identifying where the name appeared (e.g. `"RELATE_PREVIEW"`, `"--preview"`, `"relate.yaml"`).
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The unrecognized preview feature name as supplied.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl std::fmt::Display for PreviewWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "warning: unknown preview feature {} in {}; ignoring (known features: {})",
            crate::quote_message(&self.name),
            crate::escape_unsafe_output(&self.label),
            known_feature_names(),
        )
    }
}

/// Outcome of parsing preview feature names from one opt-in source (ADR-0931).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedPreview {
    features: PreviewFeatures,
    warnings: Vec<PreviewWarning>,
}

impl ParsedPreview {
    /// Enabled listed preview features.
    pub fn features(&self) -> PreviewFeatures {
        self.features
    }

    /// Warnings recorded for unrecognized preview feature names.
    pub fn warnings(&self) -> &[PreviewWarning] {
        &self.warnings
    }
}

/// The preview opt-in's resolved sources (ADR-0719 decision 3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreviewSources {
    /// [`PreviewSource::Env`]'s set.
    pub env: PreviewFeatures,
    /// [`PreviewSource::Config`]'s set.
    pub config: PreviewFeatures,
    /// [`PreviewSource::Option`]'s set.
    pub option: PreviewFeatures,
}

impl PreviewSources {
    /// Construct from the three carrier sets.
    pub fn new(env: PreviewFeatures, config: PreviewFeatures, option: PreviewFeatures) -> Self {
        Self {
            env,
            config,
            option,
        }
    }

    fn part(&self, source: PreviewSource) -> PreviewFeatures {
        let Self {
            env,
            config,
            option,
        } = *self;
        match source {
            PreviewSource::Env => env,
            PreviewSource::Config => config,
            PreviewSource::Option => option,
        }
    }

    /// The three sources' additive union (ADR-0719 decision 3).
    pub fn union(&self) -> PreviewFeatures {
        PreviewSource::ALL
            .iter()
            .copied()
            .fold(PreviewFeatures::none(), |set, source| {
                set.union(self.part(source))
            })
    }

    /// The carriers that enabled `feature`, in [`PreviewSource::ALL`]'s order.
    pub fn carriers(&self, feature: PreviewFeature) -> impl Iterator<Item = PreviewSource> {
        let this = *self;
        PreviewSource::ALL
            .iter()
            .copied()
            .filter(move |&source| this.part(source).enabled(feature))
    }
}

/// Resolved preview state for one open store: per-source sets and open-time warnings (ADR-0931).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedPreview {
    sources: PreviewSources,
    warnings: Vec<PreviewWarning>,
}

impl ResolvedPreview {
    /// Combine resolved env, config, and typed-option opt-ins into one resolved value.
    pub fn new(env: &ParsedPreview, config: &ParsedPreview, option: PreviewFeatures) -> Self {
        let sources = PreviewSources::new(env.features(), config.features(), option);
        let mut warnings = Vec::with_capacity(env.warnings.len() + config.warnings.len());
        warnings.extend(env.warnings.iter().cloned());
        warnings.extend(config.warnings.iter().cloned());
        Self { sources, warnings }
    }

    /// Per-carrier preview sets for provenance reporting (`SHOW SETTINGS`).
    pub fn sources(&self) -> PreviewSources {
        self.sources
    }

    /// Additive union of all enabled preview features.
    pub fn features(&self) -> PreviewFeatures {
        self.sources.union()
    }

    /// Warnings collected from `RELATE_PREVIEW` and `relate.yaml` at open.
    pub fn warnings(&self) -> &[PreviewWarning] {
        &self.warnings
    }
}

/// The set of preview features enabled for one open store.
/// Empty ([`PreviewFeatures::none`]) disables every gated feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewFeatures(u32);

impl Default for PreviewFeatures {
    fn default() -> Self {
        Self::none()
    }
}

impl PreviewFeatures {
    fn bit(feature: PreviewFeature) -> u32 {
        1 << (feature as u32)
    }

    /// No preview features: every gate fails closed.
    pub fn none() -> Self {
        Self(0)
    }

    /// Whether any enabled feature requires installing a store's committed
    /// ontology document at open / follow-reload (ADR-0719, ADR-0912).
    pub fn loads_ontology_document(self) -> bool {
        PREVIEW_FEATURES
            .iter()
            .any(|&feature| self.enabled(feature) && feature.loads_ontology_document())
    }

    fn parse_comma_values<'a>(
        source: PreviewSource,
        label: &str,
        values: impl IntoIterator<Item = &'a str>,
    ) -> ParsedPreview {
        Self::from_names(
            source,
            label,
            values
                .into_iter()
                .filter(|raw| !raw.trim().is_empty())
                .flat_map(|raw| raw.split(',').map(str::trim)),
        )
    }

    /// Parse one or more comma-separated kebab-case preview feature lists for a typed option (ADR-0931).
    pub fn parse_named_all<'a>(
        label: &str,
        values: impl IntoIterator<Item = &'a str>,
    ) -> ParsedPreview {
        Self::parse_comma_values(PreviewSource::Option, label, values)
    }

    /// Parse a comma-separated list of kebab-case preview feature names (ADR-0931).
    pub fn parse_named(label: &str, raw: &str) -> ParsedPreview {
        Self::parse_named_all(label, [raw])
    }

    /// Resolve already-separated preview feature names (ADR-0931).
    pub fn from_names<'a>(
        source: PreviewSource,
        label: &str,
        names: impl IntoIterator<Item = &'a str>,
    ) -> ParsedPreview {
        let mut features = Self::none();
        let mut warnings: Vec<PreviewWarning> = Vec::new();
        let mut seen_unknown: HashSet<&'a str> = HashSet::new();
        for name in names {
            if let Some(feature) = PreviewFeature::from_kebab_name(name) {
                features = features.with_feature(feature);
            } else if seen_unknown.insert(name) {
                warnings.push(PreviewWarning {
                    source,
                    label: label.to_string(),
                    name: name.to_string(),
                });
            }
        }
        ParsedPreview { features, warnings }
    }

    /// Parse an optional comma-separated preview opt-in string for a typed option (ADR-0931).
    pub fn parse_optional(label: &str, raw: Option<&str>) -> ParsedPreview {
        raw.map_or_else(ParsedPreview::default, |raw| Self::parse_named(label, raw))
    }

    /// Parse an optional `RELATE_PREVIEW` environment value (ADR-0931).
    pub fn parse_env(raw: Option<&str>) -> ParsedPreview {
        raw.map_or_else(ParsedPreview::default, Self::parse)
    }

    /// Parse a `RELATE_PREVIEW` comma-separated value (ADR-0931).
    pub fn parse(raw: &str) -> ParsedPreview {
        Self::parse_comma_values(PreviewSource::Env, PREVIEW_ENV_VAR, [raw])
    }

    /// Whether `feature` is enabled for this store.
    pub fn enabled(self, feature: PreviewFeature) -> bool {
        self.0 & Self::bit(feature) != 0
    }

    /// Enabled listed preview features in registry order (ADR-0756: hidden
    /// rows are never yielded).
    pub fn listed_enabled(self) -> impl Iterator<Item = PreviewFeature> {
        PreviewFeature::iter_listed().filter(move |&feature| self.enabled(feature))
    }

    /// Enable `feature` over an existing set.
    pub fn with_feature(self, feature: PreviewFeature) -> Self {
        Self(self.0 | Self::bit(feature))
    }

    /// Additive union of two resolved preview sets (ADR-0719).
    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The gate check: `Ok(())` when `feature` is enabled, otherwise the authored disabled error.
    pub fn require(self, feature: PreviewFeature) -> Result<(), Error> {
        if self.enabled(feature) {
            Ok(())
        } else {
            Err(preview_feature_disabled(feature))
        }
    }
}
