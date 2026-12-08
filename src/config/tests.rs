//! The product namespace every derived name starts from.

#[test]
fn product_namespace_derives_its_channel_and_topic_names() {
    // Forge refuses a namespace whose derived names are not reverse-DNS names at startup
    // (`ConfigCoreError::ReloadTopic`); a product constant, so it is checked here.
    for suffix in ["config_reload", "storage_events"] {
        super::PRODUCT_NAMESPACE
            .join(suffix)
            .unwrap_or_else(|error| panic!("{suffix}: {error}"));
    }
}
