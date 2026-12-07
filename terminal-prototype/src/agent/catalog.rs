//! Select public display fields once, before the dashboard retains a catalog.
//! Serde skips large provider instructions and other unused fields in place.
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

#[derive(Deserialize)]
struct Catalog<'a> {
    #[serde(borrow)]
    models: Vec<Model<'a>>,
}

// Keep a present null distinct from a missing display field for old catalogs.
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(d).map(Some)
}
#[derive(Deserialize, Serialize)]
struct Model<'a> {
    #[serde(default, skip_serializing)]
    visibility: serde_json::Value,
    #[serde(
        borrow,
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    slug: Option<&'a RawValue>,
    #[serde(
        borrow,
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    display_name: Option<&'a RawValue>,
    #[serde(
        borrow,
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    default_reasoning_level: Option<&'a RawValue>,
    #[serde(
        borrow,
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    supported_reasoning_levels: Option<&'a RawValue>,
    #[serde(
        borrow,
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    input_modalities: Option<&'a RawValue>,
}

pub fn project(data: &[u8]) -> serde_json::Result<String> {
    let mut catalog: Catalog<'_> = serde_json::from_slice(data)?;
    catalog.models.retain(|m| m.visibility == "list");
    serde_json::to_string(&catalog.models)
}
