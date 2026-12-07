//! GUI-06 golden fixtures: every committed fixture must validate against
//! the embedded registry (registry 1.1.0) — the same sources the web
//! golden tests snapshot. A fixture that stops validating means the
//! registry or the fixture drifted; fix one deliberately, never both
//! silently.

use ishtar_core::{GenerativeUi, ValidatedResponse};
use ishtar_openui::OpenUiContract;

const DASHBOARD: &str = include_str!("../../../contracts/openui/fixtures/dashboard.openui");
const TABLE: &str = include_str!("../../../contracts/openui/fixtures/table.openui");
const FORM: &str = include_str!("../../../contracts/openui/fixtures/form.openui");

/// The pinned registry hash (GUI-01..05): fixtures are golden only
/// against this exact contract.
const PINNED_REGISTRY_HASH: &str =
    "sha256:b2384298b7710a88faa22b5dafc480dad2c1079419697b0ef0e080cd5a9b44b8";

#[test]
fn golden_fixtures_validate_against_the_pinned_registry() {
    let contract: &dyn GenerativeUi = OpenUiContract::embedded();
    assert_eq!(contract.registry_hash(), PINNED_REGISTRY_HASH);
    for (name, source) in [("dashboard", DASHBOARD), ("table", TABLE), ("form", FORM)] {
        let validated: ValidatedResponse = contract
            .validate_response(source)
            .unwrap_or_else(|e| panic!("golden fixture {name} must validate: {e}"));
        assert_eq!(validated.source, source, "{name} source must round-trip");
        assert_eq!(validated.registry_hash, PINNED_REGISTRY_HASH);
    }
}
