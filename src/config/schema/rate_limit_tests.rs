#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use super::Config;
use super::RateLimitConfig;
use std::sync::{Arc, Mutex};
use tracing::Level;
use tracing_subscriber::{Layer, layer::Context, prelude::*};

#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

struct Message(Arc<Mutex<String>>);

impl tracing::field::Visit for Message {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            *self.0.lock().unwrap() = value.to_string();
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            *self.0.lock().unwrap() = format!("{value:?}").trim_matches('"').to_string();
        }
    }
}

impl<S: tracing::Subscriber> Layer<S> for Warnings {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        if *event.metadata().level() == Level::WARN {
            let message = Arc::new(Mutex::new(String::new()));
            event.record(&mut Message(message.clone()));
            self.0.lock().unwrap().push(message.lock().unwrap().clone());
        }
    }
}

fn parse_with_warnings(toml_text: &str) -> (Config, Vec<String>) {
    let warnings = Warnings::default();
    let subscriber = tracing_subscriber::registry().with(warnings.clone());
    let config = tracing::subscriber::with_default(subscriber, || {
        toml::from_str::<Config>(toml_text).unwrap()
    });
    let captured = warnings.0.lock().unwrap().clone();
    (config, captured)
}

#[test]
fn defaults_enable_only_the_auth_tier() {
    let (config, warnings) = parse_with_warnings("");
    let rate = &config.rate_limit;
    assert!(rate.auth.enabled, "auth tier is on by default");
    assert!(!rate.public.enabled, "public tier is off by default");
    assert!(!rate.api.enabled, "api tier is off by default");
    assert!(!rate.write.enabled, "write tier is off by default");
    assert_eq!(rate.auth.seconds_per_request.get(), 2);
    assert_eq!(rate.auth.burst_size.get(), 5);
    assert_eq!(rate.public.seconds_per_request.get(), 1);
    assert_eq!(rate.public.burst_size.get(), 30);
    assert_eq!(rate.api.seconds_per_request.get(), 1);
    assert_eq!(rate.api.burst_size.get(), 120);
    assert_eq!(rate.write.seconds_per_request.get(), 2);
    assert_eq!(rate.write.burst_size.get(), 10);
    assert!(
        warnings.is_empty(),
        "the default config logs no migration warning"
    );
}

#[test]
fn each_tier_can_be_enabled_and_disabled_explicitly() {
    let config: Config = toml::from_str(
        "[rate_limit.auth]\nenabled = false\n\
         [rate_limit.public]\nenabled = true\n\
         [rate_limit.api]\nenabled = true\n\
         [rate_limit.write]\nenabled = true\n",
    )
    .unwrap();
    let rate = &config.rate_limit;
    assert!(!rate.auth.enabled);
    assert!(rate.public.enabled);
    assert!(rate.api.enabled);
    assert!(rate.write.enabled);

    let config: Config = toml::from_str(
        "[rate_limit.auth]\nenabled = true\n\
         [rate_limit.public]\nenabled = false\n\
         [rate_limit.api]\nenabled = false\n\
         [rate_limit.write]\nenabled = false\n",
    )
    .unwrap();
    let rate = &config.rate_limit;
    assert!(rate.auth.enabled);
    assert!(!rate.public.enabled);
    assert!(!rate.api.enabled);
    assert!(!rate.write.enabled);
}

#[test]
fn legacy_global_enabled_true_turns_every_tier_on_with_one_warning() {
    let (config, warnings) = parse_with_warnings(
        "[rate_limit]\nenabled = true\n\
         [rate_limit.auth]\nburst_size = 9\n\
         [rate_limit.public]\nseconds_per_request = 3\n",
    );
    let rate = &config.rate_limit;
    assert!(rate.auth.enabled);
    assert!(rate.public.enabled);
    assert!(rate.api.enabled);
    assert!(rate.write.enabled);
    assert_eq!(rate.auth.burst_size.get(), 9, "legacy tier values are kept");
    assert_eq!(rate.public.seconds_per_request.get(), 3);
    assert_eq!(warnings.len(), 1, "one WARN per translated read");
    let warning = &warnings[0];
    for key in [
        "rate_limit.auth.enabled",
        "rate_limit.public.enabled",
        "rate_limit.api.enabled",
        "rate_limit.write.enabled",
    ] {
        assert!(warning.contains(key), "warning names {key}: {warning}");
    }
}

#[test]
fn legacy_global_enabled_false_turns_every_tier_off_with_one_warning() {
    let (config, warnings) = parse_with_warnings(
        "[rate_limit]\nenabled = false\n\
         [rate_limit.auth]\nburst_size = 7\n",
    );
    let rate = &config.rate_limit;
    assert!(!rate.auth.enabled);
    assert!(!rate.public.enabled);
    assert!(!rate.api.enabled);
    assert!(!rate.write.enabled);
    assert_eq!(rate.auth.burst_size.get(), 7);
    assert_eq!(warnings.len(), 1);
}

#[test]
fn explicit_tier_switch_wins_over_legacy_global_switch() {
    let config: Config =
        toml::from_str("[rate_limit]\nenabled = true\n[rate_limit.public]\nenabled = false\n")
            .unwrap();
    assert!(config.rate_limit.auth.enabled);
    assert!(!config.rate_limit.public.enabled);
}

#[test]
fn serialized_config_carries_per_tier_switches_not_the_global_switch() {
    let text = toml::to_string(&RateLimitConfig::default()).unwrap();
    let value: toml::Value = toml::from_str(&text).unwrap();
    assert!(
        value.get("enabled").is_none(),
        "the global switch is no longer written: {text}"
    );
    let parsed: RateLimitConfig = toml::from_str(&text).unwrap();
    assert!(parsed.auth.enabled);
    assert!(!parsed.public.enabled);
    assert!(!parsed.api.enabled);
    assert!(!parsed.write.enabled);
}
