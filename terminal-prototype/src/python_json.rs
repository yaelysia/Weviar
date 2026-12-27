//! JSON fragments for deployed Python keys. Callers own separators and key order.
use weviar_core::identity::push_hex;

pub(crate) fn ascii(value: &(impl serde::Serialize + ?Sized)) -> serde_json::Result<String> {
    let text = serde_json::to_string(value)?;
    if text.is_ascii() && !text.contains('\x7f') {
        return Ok(text);
    }
    let mut encoded = String::with_capacity(text.len());
    for unit in text.encode_utf16() {
        if unit < 127 {
            encoded.push(unit as u8 as char);
        } else {
            encoded.push_str("\\u");
            push_hex(&mut encoded, &unit.to_be_bytes());
        }
    }
    Ok(encoded)
}
