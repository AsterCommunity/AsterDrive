//! A `--database-url` override is validated with the rest of the configuration.

use super::CliContext;
use crate::config::ConfigLocation;

/// What a CLI command runs on its context: the override applied, then the whole configuration
/// validated (every section, then the cross-section rules).
fn context_for(database_url: &str) -> crate::errors::Result<CliContext> {
    let dir = aster_forge_test::temp::TestTempDir::new("cli-database-override");
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "").unwrap();
    let location = ConfigLocation::resolve(Some(&path), None)?;
    let context = CliContext::existing(&location, Some(database_url))?;
    aster_forge_config::ValidatableConfig::validate(&context.config)
        .map_err(|error| crate::errors::AsterError::config_error(error.to_string()))?;
    Ok(context)
}

#[test]
fn an_invalid_database_section_from_the_override_is_refused() {
    for url in ["redis://localhost/0", "   "] {
        let error = match context_for(url) {
            Ok(_) => panic!("{url:?}: an invalid database override must be refused"),
            Err(error) => error,
        };
        assert!(
            error.message().to_lowercase().contains("database"),
            "{url:?}: the refusal names the database setting: {error}"
        );
    }
}

#[test]
fn a_valid_database_override_is_accepted() {
    let context = context_for("sqlite::memory:").expect("a valid override is accepted");
    assert_eq!(context.database.pool_size, 1);
}
