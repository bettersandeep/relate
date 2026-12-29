//! The store-contract rows of `SHOW SETTINGS` (ADR-0719 decision 6,
//! ADR-0804): the rows the store's own resolved contract adds to the
//! static Neo4j settings catalog beside it — one per enabled preview
//! feature, and the markdown vault's resolved exclusion list. The row
//! text, its two producers and the provenance labels live here; the
//! static table, the row rendering and the name-filter machinery stay
//! in `settings.rs` (the no-1k-line rule, LABS-311: the file's own
//! established child-module shape).

/// The store's resolved preview surface as SHOW SETTINGS text (ADR-0719
/// decision 6): one row per ENABLED feature, named
/// `relate.preview.<kebab-name>` — a gated feature that is off is named
/// by nothing (ADR-0593's rule: discovery agrees with callability), so a
/// store with none enabled adds no rows. A hidden row is named by
/// nothing either, even when the typed carrier enables it (ADR-0756:
/// the fixture path is sanctioned for the enabled behavior, not for the
/// listing — the same listed-rows-only filter the fail-closed
/// known-names error renders through). The description carries the
/// provenance — which of the three additive sources enabled the
/// feature, every real open attributing each feature to at least one
/// (the union derives from exactly these parts).
pub(super) fn preview_setting_text(
    sources: &relate_core::PreviewSources,
) -> Vec<ContractSettingText> {
    let union = sources.union();
    // The registry's own listed partition (ADR-0756) — the same
    // derivation the fail-closed known-names list renders through.
    union
        .listed_enabled()
        .map(|feature| {
            // The provenance, joined for the multi-source case.
            let enabled_by = sources
                .carriers(feature)
                .map(provenance_label)
                .collect::<Vec<_>>()
                .join(" + ");
            ContractSettingText {
                name: format!("relate.preview.{}", feature.kebab_name()),
                value: "true".to_string(),
                default: "false".to_string(),
                valid_values: "A boolean.",
                description: format!(
                    "The preview feature opt-in resolved at open; enabled by {enabled_by}."
                ),
            }
        })
        .collect()
}

/// The folder store's resolved exclusion list as SHOW SETTINGS text
/// (ADR-0804): one row — `relate.folder.exclude`, value the JSON
/// array of the canonical patterns — while the list is non-empty; a
/// store that declares none adds no row (the preview rows' rule: the
/// report agrees with the effect, and an empty list excludes nothing).
/// The description carries the provenance — the store's config file,
/// the one source there is — beside the effect it declares.
pub(super) fn folder_exclude_setting_text(patterns: &[String]) -> Option<ContractSettingText> {
    if patterns.is_empty() {
        return None;
    }
    Some(ContractSettingText {
        name: "relate.folder.exclude".to_string(),
        // The resolved list as one JSON array string — unambiguous the
        // way a comma join over patterns carrying commas would not be.
        value: serde_json::to_string(patterns).expect("serializing a list of strings cannot fail"),
        default: "[]".to_string(),
        valid_values: "A list of store-root-relative glob patterns.",
        description: format!(
            "The folder store paths kept out of the walk, resolved once at open; \
             declared by {} — excluded paths are never parsed, guarded or written.",
            store_config_label()
        ),
    })
}

/// One resolved store-contract row's owned text — the columns a
/// contract row computes (a preview feature's, ADR-0719 decision 6,
/// and the markdown exclusion list's, ADR-0804); [`Self::setting`]
/// lends it to the catalog.
pub(super) struct ContractSettingText {
    pub(super) name: String,
    /// The row's value: the resolved fact as text (`"true"` for a
    /// preview feature, the JSON array for the exclusion list).
    pub(super) value: String,
    /// The value's spelling with nothing declared — the default the
    /// sources override.
    pub(super) default: String,
    /// The value's own valid-value text — each producer states its
    /// row's shape (a boolean opt-in, a list of patterns), never one
    /// fabricated text stamped over both.
    pub(super) valid_values: &'static str,
    pub(super) description: String,
}

/// How a `SHOW SETTINGS` text names the store's committed config file —
/// the one label the preview provenance and the exclusion row's
/// description share, never two spellings of the same source.
fn store_config_label() -> String {
    format!("the store's {}", relate_core::STORE_CONFIG_FILE)
}

/// How a `SHOW SETTINGS` description names one preview carrier — the
/// report's own text, beside the rest of the row it completes. The
/// typed carrier is named neutrally: every surface serves this catalog,
/// and each spells its opt-in its own way (a flag, a keyword, a
/// parameter).
fn provenance_label(source: relate_core::PreviewSource) -> String {
    match source {
        relate_core::PreviewSource::Env => relate_core::PREVIEW_ENV_VAR.to_string(),
        relate_core::PreviewSource::Config => store_config_label(),
        relate_core::PreviewSource::Option => "the typed opt-in".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use crate::graph::Graph;
    use relate_core::Value;

    fn show(query: &str) -> Vec<crate::row::Row> {
        crate::exec::test_support::show_catalog_rows(&Graph::default(), query)
    }

    /// A graph whose resolved preview set enables `ontology` through
    /// `RELATE_PREVIEW` alone.
    fn ontology_by_env() -> Graph {
        let mut enabled = Graph::default();
        enabled.configure_preview(relate_core::PreviewSources {
            env: relate_core::PreviewFeatures::none()
                .with_feature(relate_core::PreviewFeature::Ontology),
            ..relate_core::PreviewSources::default()
        });
        enabled
    }

    /// ADR-0719 decision 6: nothing while off — a gated feature that is
    /// off is named by nothing (ADR-0593's rule, the SHOW PROCEDURES
    /// shape).
    #[test]
    fn no_preview_row_while_off() {
        assert!(
            show("SHOW SETTINGS YIELD name WHERE name STARTS WITH 'relate.preview.'").is_empty()
        );
    }

    /// ADR-0719 decision 6: one row per ENABLED feature —
    /// `relate.preview.<kebab-name>` — with honest metadata, and a
    /// description naming the source that enabled it.
    #[test]
    fn an_enabled_feature_has_one_row_naming_its_source() {
        let enabled = ontology_by_env();
        let rows = crate::exec::test_support::show_catalog_rows(
            &enabled,
            "SHOW SETTINGS YIELD name, value, isDynamic, isExplicitlySet, validValues, \
             description WHERE name STARTS WITH 'relate.preview.'",
        );
        assert_eq!(rows.len(), 1, "exactly the enabled feature");
        assert_eq!(
            rows[0].get("name"),
            Some(&Value::String("relate.preview.ontology".into()))
        );
        assert_eq!(rows[0].get("value"), Some(&Value::String("true".into())));
        assert_eq!(rows[0].get("isDynamic"), Some(&Value::Bool(false)));
        assert_eq!(rows[0].get("isExplicitlySet"), Some(&Value::Bool(true)));
        // The row's own shape: a boolean opt-in.
        assert_eq!(
            rows[0].get("validValues"),
            Some(&Value::String("A boolean.".into()))
        );
        // The provenance names the enabling source.
        let description = rows[0]
            .get("description")
            .and_then(crate::exec::test_support::string_cell)
            .expect("the description column");
        assert_eq!(
            description,
            "The preview feature opt-in resolved at open; \
             enabled by RELATE_PREVIEW."
        );
    }

    /// A hidden row stays unnamed even when the typed carrier enables it
    /// (ADR-0756): the fixture path serves the enabled behavior, never
    /// the listing — a connected client reading `SHOW SETTINGS` must not
    /// learn a scope no preview source can name.
    #[test]
    fn a_typed_enabled_hidden_row_adds_no_settings_row() {
        let mut graph = Graph::default();
        graph.configure_preview(relate_core::PreviewSources {
            option: relate_core::PreviewFeatures::none()
                .with_feature(relate_core::PreviewFeature::GraphTypeShowVariants)
                .with_feature(relate_core::PreviewFeature::Ontology),
            ..relate_core::PreviewSources::default()
        });
        let rows = crate::exec::test_support::show_catalog_rows(
            &graph,
            "SHOW SETTINGS YIELD name WHERE name STARTS WITH 'relate.preview.' RETURN name",
        );
        let names: Vec<String> = rows
            .iter()
            .map(|row| {
                row.get("name")
                    .and_then(crate::exec::test_support::string_cell)
                    .expect("name")
            })
            .collect();
        assert_eq!(names, vec!["relate.preview.ontology".to_string()]);
    }

    /// A multi-source open attributes each feature to its own carriers —
    /// and a feature two sources carry names both, in order.
    #[test]
    fn a_stacked_feature_names_every_carrier_in_order() {
        let mut stacked = Graph::default();
        // Each carrier in its own shape: the variable parses its comma
        // grammar, the store-committed list arrives as names, the typed
        // option as an already-resolved set — and the name-resolved
        // carriers carry listed rows only (ADR-0756).
        stacked.configure_preview(relate_core::PreviewSources {
            env: relate_core::PreviewFeatures::parse("ontology").features(),
            config: relate_core::PreviewFeatures::from_names(
                relate_core::PreviewSource::Config,
                relate_core::STORE_CONFIG_FILE,
                ["mixed-label-syntax"],
            )
            .features(),
            option: relate_core::PreviewFeatures::none()
                .with_feature(relate_core::PreviewFeature::Ontology),
        });
        let rows = crate::exec::test_support::show_catalog_rows(
            &stacked,
            "SHOW SETTINGS YIELD name, description \
             WHERE name STARTS WITH 'relate.preview.' RETURN name, description",
        );
        let by_name: std::collections::BTreeMap<String, String> = rows
            .iter()
            .map(|row| {
                (
                    row.get("name")
                        .and_then(crate::exec::test_support::string_cell)
                        .expect("name"),
                    row.get("description")
                        .and_then(crate::exec::test_support::string_cell)
                        .expect("description"),
                )
            })
            .collect();
        assert_eq!(
            by_name
                .get("relate.preview.mixed-label-syntax")
                .map(String::as_str),
            Some(
                "The preview feature opt-in resolved at open; \
                 enabled by the store's relate.yaml."
            ),
            "the single-source feature names its one source"
        );
        assert_eq!(
            by_name.get("relate.preview.ontology").map(String::as_str),
            Some(
                "The preview feature opt-in resolved at open; \
                 enabled by RELATE_PREVIEW + the typed opt-in."
            ),
            "the stacked feature names both its sources, in order"
        );
    }

    /// The combined catalog keeps the name order: the added rows land by
    /// name, never appended past a later static row.
    #[test]
    fn the_combined_catalog_stays_name_sorted() {
        let enabled = ontology_by_env();
        let names: Vec<String> =
            crate::exec::test_support::show_catalog_rows(&enabled, "SHOW SETTINGS YIELD name")
                .iter()
                .map(|row| {
                    row.get("name")
                        .and_then(Value::as_string)
                        .map(str::to_string)
                })
                .collect::<Option<_>>()
                .expect("every row carries a name");
        assert!(names.contains(&"relate.preview.ontology".to_string()));
        assert!(
            names.windows(2).all(|pair| pair[0] <= pair[1]),
            "the catalog stays name-sorted: {names:?}"
        );
    }

    /// The name-filtered form selects a preview row like any other
    /// setting — and while the feature is off the name selects
    /// nothing, the ordinary empty answer for a non-existing setting.
    #[test]
    fn the_names_form_selects_preview_rows() {
        let enabled = ontology_by_env();
        let rows = crate::exec::test_support::show_catalog_rows(
            &enabled,
            "SHOW SETTINGS 'relate.preview.ontology' YIELD name, value",
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("value"), Some(&Value::String("true".into())));
        // Off: the row does not exist, the filter finds nothing.
        assert!(show("SHOW SETTINGS 'relate.preview.ontology' YIELD name").is_empty());
    }

    /// ADR-0804: nothing while undeclared — an empty exclusion list
    /// adds no row, the preview rows' rule (the report agrees with the
    /// effect: an empty list excludes nothing).
    #[test]
    fn no_exclusion_row_while_undeclared() {
        assert!(show("SHOW SETTINGS YIELD name WHERE name = 'relate.folder.exclude'").is_empty());
    }

    /// ADR-0804: the resolved list reports as one row —
    /// `relate.folder.exclude`, value the JSON array of the canonical
    /// patterns, honest metadata, and a description naming the store's
    /// config file — and the combined catalog keeps its name order
    /// with the row in place.
    #[test]
    fn a_declared_exclusion_list_reports_the_resolved_row() {
        let mut store = Graph::default();
        store.configure_markdown_exclude(vec!["inbox/**".to_string(), "drafts/*.md".to_string()]);
        let rows = crate::exec::test_support::show_catalog_rows(
            &store,
            "SHOW SETTINGS YIELD name, value, isDynamic, isExplicitlySet, defaultValue, \
             validValues, description WHERE name = 'relate.folder.exclude'",
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get("name"),
            Some(&Value::String("relate.folder.exclude".into()))
        );
        // One JSON array string — unambiguous where a comma join over
        // patterns carrying commas would not be.
        assert_eq!(
            rows[0].get("value"),
            Some(&Value::String("[\"inbox/**\",\"drafts/*.md\"]".into()))
        );
        assert_eq!(rows[0].get("isDynamic"), Some(&Value::Bool(false)));
        assert_eq!(rows[0].get("isExplicitlySet"), Some(&Value::Bool(true)));
        assert_eq!(
            rows[0].get("defaultValue"),
            Some(&Value::String("[]".into()))
        );
        // The row's own shape: a list of patterns.
        assert_eq!(
            rows[0].get("validValues"),
            Some(&Value::String(
                "A list of store-root-relative glob patterns.".into()
            ))
        );
        let description = rows[0]
            .get("description")
            .and_then(crate::exec::test_support::string_cell)
            .expect("the description column");
        assert_eq!(
            description,
            "The folder store paths kept out of the walk, resolved once at open; \
             declared by the store's relate.yaml — excluded paths are never parsed, \
             guarded or written."
        );
        // The name-filtered form selects the contract row like any
        // other setting.
        let selected = crate::exec::test_support::show_catalog_rows(
            &store,
            "SHOW SETTINGS 'relate.folder.exclude' YIELD name, value",
        );
        assert_eq!(selected.len(), 1);
        // The combined catalog keeps the name order with the row in
        // place (`relate.folder.exclude` sorts before every
        // `relate.preview.*` row).
        let names: Vec<String> =
            crate::exec::test_support::show_catalog_rows(&store, "SHOW SETTINGS YIELD name")
                .iter()
                .map(|row| {
                    row.get("name")
                        .and_then(Value::as_string)
                        .map(str::to_string)
                })
                .collect::<Option<_>>()
                .expect("every row carries a name");
        assert!(names.contains(&"relate.folder.exclude".to_string()));
        assert!(
            names.windows(2).all(|pair| pair[0] <= pair[1]),
            "the catalog stays name-sorted: {names:?}"
        );
    }
}
