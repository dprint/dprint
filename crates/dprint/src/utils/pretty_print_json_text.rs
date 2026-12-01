use serde_json::Value;
use std::collections::BTreeMap;

pub fn pretty_print_json_text(text: &str) -> Result<String, serde_json::Error> {
  // use a BTreeMap in order to serialize the keys in order
  let key_values: BTreeMap<String, Value> = serde_json::from_str(text)?;
  serde_json::to_string_pretty(&key_values)
}
